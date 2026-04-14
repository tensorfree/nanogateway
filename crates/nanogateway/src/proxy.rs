use async_trait::async_trait;
use bytes::Bytes;
use nanogateway_config::Config;
use pingora_core::Result;
use pingora_core::upstreams::peer::HttpPeer;
use pingora_http::RequestHeader;
use pingora_proxy::{ProxyHttp, Session};
use std::sync::Arc;

pub struct NanoGatewayProxy {
    config: Arc<Config>,
}

impl NanoGatewayProxy {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

/// Per-request context: stores the resolved provider hostname and the stripped path.
/// All fields are overwritten in `request_filter` before use.
#[derive(Default)]
pub struct RequestContext {
    provider_hostname: String,
    use_tls: bool,
    downstream_path: String,
}

/// Extracts the provider name from the first path segment.
/// e.g. "/openai/v1/chat/completions" → ("openai", "/v1/chat/completions")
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

        let Some(provider_config) = self.config.providers.get(provider_name) else {
            let body = format!("unknown provider: {provider_name}\n");
            let _ = session
                .respond_error_with_body(404, Bytes::from(body))
                .await;
            return Ok(true);
        };

        ctx.provider_hostname = provider_config.hostname.clone();
        ctx.use_tls = provider_config.use_tls;
        ctx.downstream_path = match uri.query() {
            Some(querystring) => format!("{path_without_provider}?{querystring}"),
            None => path_without_provider.to_owned(),
        };

        Ok(false)
    }

    /// Returns the upstream peer to connect to, based on the provider resolved in `request_filter`.
    /// If the hostname includes a port (e.g. "localhost:3000"), it is used as-is.
    /// Otherwise, defaults to 443 for TLS or 80 for plain HTTP.
    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let addr = if ctx.provider_hostname.contains(':') {
            ctx.provider_hostname.clone()
        } else if ctx.use_tls {
            format!("{}:443", ctx.provider_hostname)
        } else {
            format!("{}:80", ctx.provider_hostname)
        };

        let sni = if ctx.use_tls {
            // SNI should be the hostname without the port
            ctx.provider_hostname
                .split(':')
                .next()
                .unwrap_or(&ctx.provider_hostname)
                .to_owned()
        } else {
            String::new()
        };

        let peer = Box::new(HttpPeer::new(addr, ctx.use_tls, sni));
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

        // Set the Host header to the upstream hostname
        upstream_request
            .insert_header("Host", &ctx.provider_hostname)
            .map_err(|e| {
                pingora_core::Error::explain(
                    pingora_core::ErrorType::HTTPStatus(400),
                    format!("bad header: {e}"),
                )
            })?;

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
