use async_trait::async_trait;
use bytes::Bytes;
use nanogateway_config::{Config, CredentialError, ProviderConfig, ResolvedCredential, is_allowed};
use pingora_core::Result;
use pingora_core::upstreams::peer::HttpPeer;
use pingora_http::RequestHeader;
use pingora_proxy::{ProxyHttp, Session};
use secrecy::ExposeSecret;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

pub struct NanoGatewayProxy {
    config: Arc<Config>,
    /// Credentials resolved at startup, keyed by provider name.
    resolved_credentials: HashMap<String, ResolvedProviderCredentials>,
}

struct ResolvedProviderCredentials {
    default: ResolvedCredential,
    special_routes: Vec<Option<ResolvedCredential>>,
}

impl ResolvedProviderCredentials {
    fn for_request(&self, matched_special_route_index: Option<usize>) -> &ResolvedCredential {
        matched_special_route_index
            .and_then(|idx| self.special_routes.get(idx))
            .and_then(|credential| credential.as_ref())
            .unwrap_or(&self.default)
    }
}

fn resolve_provider_credentials(
    provider: &ProviderConfig,
) -> std::result::Result<ResolvedProviderCredentials, Vec<CredentialError>> {
    let mut errors = Vec::new();
    let mut default = None;

    match provider.credential.resolve() {
        Ok(resolved) => default = Some(resolved),
        Err(err) => errors.push(err),
    }

    let mut special_routes = Vec::with_capacity(provider.special_routes.len());
    for special_route in &provider.special_routes {
        match special_route.credential() {
            Some(credential) => match credential.resolve() {
                Ok(resolved) => special_routes.push(Some(resolved)),
                Err(err) => {
                    errors.push(err);
                    special_routes.push(None);
                }
            },
            None => special_routes.push(None),
        }
    }

    if errors.is_empty()
        && let Some(default) = default
    {
        return Ok(ResolvedProviderCredentials {
            default,
            special_routes,
        });
    }

    Err(errors)
}

fn credential_header(credential: &ResolvedCredential) -> Option<(String, String)> {
    match credential {
        ResolvedCredential::Bearer(secret) => Some((
            "Authorization".to_owned(),
            format!("Bearer {}", secret.expose_secret()),
        )),
        ResolvedCredential::Header { value, header } => {
            Some((header.clone(), value.expose_secret().to_string()))
        }
        ResolvedCredential::None => None,
    }
}

impl NanoGatewayProxy {
    /// Creates a new proxy, resolving all provider credentials eagerly.
    ///
    /// Providers not in `user_specified_providers` are considered optional:
    /// if their credential fails to resolve (e.g. env var not set), they are
    /// silently removed. User-specified providers always fail hard.
    pub fn new(
        mut config: Config,
        user_specified_providers: &HashSet<String>,
    ) -> Result<Self, Vec<CredentialError>> {
        let mut errors = Vec::new();
        let mut resolved_credentials = HashMap::new();
        let mut providers_to_remove = Vec::new();

        for (name, provider) in &config.providers {
            match resolve_provider_credentials(provider) {
                Ok(resolved) => {
                    resolved_credentials.insert(name.clone(), resolved);
                }
                Err(provider_errors) => {
                    if user_specified_providers.contains(name) {
                        // User explicitly configured this provider — hard error.
                        errors.extend(provider_errors);
                    } else {
                        // Builtin default provider — silently skip.
                        for error in provider_errors {
                            tracing::info!("skipping builtin provider `{name}`: {}", error);
                        }
                        providers_to_remove.push(name.clone());
                    }
                }
            }
        }

        if !errors.is_empty() {
            return Err(errors);
        }

        for name in &providers_to_remove {
            config.providers.remove(name);
        }

        Ok(Self {
            config: Arc::new(config),
            resolved_credentials,
        })
    }
}

/// Indicates whether the request body needs special inspection.
#[derive(Default)]
enum BodyInspection {
    #[default]
    None,
    /// Buffer the body and extract the `model` field for allowlist/denylist checking.
    CheckModel { buffer: Vec<u8> },
}

/// Per-request context populated in `request_filter`, consumed by later hooks.
pub struct RequestContext {
    provider_name: String,
    downstream_path: String,
    body_inspection: BodyInspection,
    matched_special_route_index: Option<usize>,
}

impl Default for RequestContext {
    fn default() -> Self {
        Self {
            provider_name: String::new(),
            downstream_path: String::new(),
            body_inspection: BodyInspection::None,
            matched_special_route_index: None,
        }
    }
}

fn parse_provider_from_path(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.strip_prefix('/')?;
    let (provider, rest) = match trimmed.find('/') {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, "/"),
    };
    if provider.is_empty() {
        return None;
    }
    Some((provider, rest))
}

#[async_trait]
impl ProxyHttp for NanoGatewayProxy {
    type CTX = RequestContext;

    fn new_ctx(&self) -> Self::CTX {
        RequestContext::default()
    }

    /// Runs before proxying. Parses the provider name from the first path segment,
    /// looks it up in the config, and populates the request context.
    /// Returns an error response (400/404) early if the path is invalid or the provider is unknown.
    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        let uri = &session.req_header().uri;

        let Some((provider_name, path_without_provider)) = parse_provider_from_path(uri.path())
        else {
            let _ = session
                .respond_error_with_body(
                    400,
                    Bytes::from_static(b"missing provider name in path\n"),
                )
                .await;
            return Ok(true);
        };

        let Some(provider) = self.config.providers.get(provider_name) else {
            let body = format!("unknown provider: {provider_name}\n");
            let _ = session
                .respond_error_with_body(404, Bytes::from(body))
                .await;
            return Ok(true);
        };

        // Check route allowlist/denylist (path without the provider prefix, no query string).
        if !is_allowed(
            path_without_provider,
            provider.route_allowlist.as_deref(),
            provider.route_denylist.as_deref(),
        ) {
            let _ = session
                .respond_error_with_body(
                    403,
                    Bytes::from(format!("route not allowed: {path_without_provider}\n")),
                )
                .await;
            return Ok(true);
        }

        ctx.matched_special_route_index = provider
            .special_routes
            .iter()
            .position(|special_route| special_route.route().matches(path_without_provider));

        // Check model allowlist/denylist if configured and this is a matched special route.
        if (provider.model_allowlist.is_some() || provider.model_denylist.is_some())
            && let Some(idx) = ctx.matched_special_route_index
        {
            let special_route = &provider.special_routes[idx];

            // URL-based model extraction (e.g. Google: model is in the path).
            if special_route.must_check_model_in_url() {
                match special_route.check_model_in_url(path_without_provider) {
                    Some(model)
                        if !is_allowed(
                            model,
                            provider.model_allowlist.as_deref(),
                            provider.model_denylist.as_deref(),
                        ) =>
                    {
                        let _ = session
                            .respond_error_with_body(
                                403,
                                Bytes::from(format!("model not allowed: {model}\n")),
                            )
                            .await;
                        return Ok(true);
                    }
                    None => {
                        // Route should extract model from URL but regex has no capture group;
                        // deny the request since we can't enforce the model policy.
                        let _ = session
                            .respond_error_with_body(
                                403,
                                Bytes::from(
                                    "model not allowed: unable to extract model from URL\n",
                                ),
                            )
                            .await;
                        return Ok(true);
                    }
                    Some(_) => {} // Model is allowed, continue.
                }
            }

            // Body-based model extraction (e.g. OpenAI/Anthropic: model is in JSON body).
            // Note: Pingora connects to the upstream and sends request headers before
            // `request_body_filter` runs, so a denied model still opens a connection
            // and leaks headers. No inference is triggered since the body is withheld.
            if special_route.must_check_model_in_body() {
                ctx.body_inspection = BodyInspection::CheckModel { buffer: Vec::new() };
            }
        }

        ctx.provider_name = provider_name.to_owned();
        ctx.downstream_path = match uri.query() {
            Some(querystring) => format!("{path_without_provider}?{querystring}"),
            None => path_without_provider.to_owned(),
        };

        Ok(false)
    }

    /// Buffers and inspects the request body for special routes (e.g. extracting `model`
    /// from OpenAI-style chat completion requests for allowlist/denylist checking).
    async fn request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        let BodyInspection::CheckModel { buffer } = &mut ctx.body_inspection else {
            return Ok(());
        };

        // Take the chunk to prevent Pingora from forwarding it upstream before
        // the model check completes. We'll restore the full body after the check passes.
        if let Some(data) = body.take() {
            buffer.extend_from_slice(&data);
        }

        if !end_of_stream {
            return Ok(());
        }

        // Parse the buffered body as JSON and extract the `model` field.
        let parsed: serde_json::Value = match serde_json::from_slice(buffer) {
            Ok(v) => v,
            Err(_) => {
                let _ = session
                    .respond_error_with_body(400, Bytes::from_static(b"invalid JSON body\n"))
                    .await;
                return pingora_core::Error::e_explain(
                    pingora_core::ErrorType::HTTPStatus(400),
                    "invalid JSON body",
                );
            }
        };

        let Some(model) = parsed.get("model").and_then(|v| v.as_str()) else {
            let _ = session
                .respond_error_with_body(
                    400,
                    Bytes::from_static(b"missing `model` field in request body\n"),
                )
                .await;
            return pingora_core::Error::e_explain(
                pingora_core::ErrorType::HTTPStatus(400),
                "missing `model` field in request body",
            );
        };

        // Check model against allowlist/denylist.
        let provider = &self.config.providers[&ctx.provider_name];
        if !is_allowed(
            model,
            provider.model_allowlist.as_deref(),
            provider.model_denylist.as_deref(),
        ) {
            let _ = session
                .respond_error_with_body(403, Bytes::from(format!("model not allowed: {model}\n")))
                .await;
            return pingora_core::Error::e_explain(
                pingora_core::ErrorType::HTTPStatus(403),
                format!("model not allowed: {model}"),
            );
        }

        // Model check passed — restore the full buffered body for upstream forwarding.
        *body = Some(Bytes::from(std::mem::take(buffer)));

        Ok(())
    }

    /// Returns the upstream peer to connect to, based on the provider resolved in `request_filter`.
    /// If the hostname includes a port (e.g. "localhost:3000"), it is used as-is.
    /// Otherwise, defaults to 443 for TLS or 80 for plain HTTP.
    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        // Safe: request_filter already validated the provider exists.
        let provider = &self.config.providers[&ctx.provider_name];

        let (host, port) = match provider.hostname.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (provider.hostname.as_str(), None),
        };

        let addr = match port {
            Some(p) => format!("{host}:{p}"),
            None if provider.use_tls => format!("{host}:443"),
            None => format!("{host}:80"),
        };

        let sni = if provider.use_tls {
            host.to_owned()
        } else {
            String::new()
        };

        let peer = Box::new(HttpPeer::new(addr, provider.use_tls, sni));
        Ok(peer)
    }

    /// Modifies the request before it's sent upstream: strips the provider prefix from
    /// the path and sets the Host header to the upstream hostname.
    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        // Strip the provider prefix from the path
        let uri: http::Uri = ctx.downstream_path.parse().map_err(|e| {
            pingora_core::Error::explain(
                pingora_core::ErrorType::HTTPStatus(400),
                format!("bad URI: {e}"),
            )
        })?;
        upstream_request.set_uri(uri);

        // Safe: request_filter already validated the provider exists.
        let provider = &self.config.providers[&ctx.provider_name];

        // Set the Host header to the upstream hostname
        upstream_request
            .insert_header("Host", &provider.hostname)
            .map_err(|e| {
                pingora_core::Error::explain(
                    pingora_core::ErrorType::HTTPStatus(400),
                    format!("bad header: {e}"),
                )
            })?;

        // Inject the resolved credential as an HTTP header, overriding any existing one.
        let credential_header =
            self.resolved_credentials
                .get(&ctx.provider_name)
                .and_then(|credentials| {
                    credential_header(credentials.for_request(ctx.matched_special_route_index))
                });
        if let Some((header_name, header_value)) = credential_header {
            upstream_request
                .insert_header(header_name, header_value)
                .map_err(|e| {
                    pingora_core::Error::explain(
                        pingora_core::ErrorType::HTTPStatus(400),
                        format!("bad header: {e}"),
                    )
                })?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_provider_from_path() {
        let (name, rest) = parse_provider_from_path("/openai/v1/chat/completions").expect("valid");
        assert_eq!(name, "openai");
        assert_eq!(rest, "/v1/chat/completions");
    }

    #[test]
    fn test_parse_provider_from_path_no_trailing() {
        let (name, rest) = parse_provider_from_path("/openai").expect("valid");
        assert_eq!(name, "openai");
        assert_eq!(rest, "/");
    }

    #[test]
    fn test_parse_provider_from_path_empty() {
        assert!(parse_provider_from_path("/").is_none());
    }

    #[test]
    fn test_parse_provider_from_path_no_slash() {
        assert!(parse_provider_from_path("").is_none());
    }
}
