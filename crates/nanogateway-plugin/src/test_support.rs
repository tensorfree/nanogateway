//! In-process gateway harness for plugin tests.
//!
//! Enable with the `test-support` feature on `nanogateway-plugin`. Builds
//! an [`axum::Router`] that runs an arbitrary chain of plugins as
//! middleware, with a caller-supplied handler at `/` and `/{*path}`. Use
//! it from plugin-crate tests when you want to verify behavior through
//! the real chain middleware without spawning the gateway binary.
//!
//! `.expect()` / `.unwrap()` are deliberate here: this module is
//! test-only infrastructure where panicking on programmer error
//! (malformed test request, oversized response) is what we want.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test-only helpers panic on invalid inputs by design"
)]
//!
//! ```ignore
//! use std::sync::Arc;
//! use axum::routing::any;
//! use nanogateway_plugin::test_support::{TestGateway, echo_handler};
//!
//! let gateway = TestGateway::builder()
//!     .plugin(Arc::new(my_plugin))
//!     .upstream(any(echo_handler))
//!     .build();
//! let response = gateway.get("/v1/messages").await;
//! assert_eq!(response.status, 200);
//! ```

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::routing::{MethodRouter, any};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use tower::ServiceExt;

use crate::{
    CelEvaluator, Identity, InMemoryStateBackend, Plugin, PluginChain, PluginChainState,
    StateBackend, plugin_chain_middleware,
};

/// Body cap on `TestResponse` body collection. Plugin tests never need
/// to round-trip multi-megabyte payloads; a hard cap protects against
/// accidental infinite-stream bugs in plugins under test.
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;

/// A fully-assembled in-process gateway. Hold the [`TestGateway`] for the
/// duration of a test; each `.send(...)` / `.get(...)` / `.post(...)`
/// drives one request through the plugin chain.
pub struct TestGateway {
    router: Router,
}

impl TestGateway {
    pub fn builder() -> TestGatewayBuilder {
        TestGatewayBuilder::default()
    }

    /// Send a request through the assembled router and collect the full
    /// response. The router is cloned for each call so a single
    /// `TestGateway` can drive many requests.
    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("axum::Router as a Service is infallible");
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, MAX_RESPONSE_BODY_BYTES)
            .await
            .expect("test response body should fit");
        TestResponse {
            status: parts.status,
            headers: parts.headers,
            body: bytes,
        }
    }

    pub async fn get(&self, path: &str) -> TestResponse {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())
            .expect("valid test request");
        self.send(request).await
    }

    pub async fn post(&self, path: &str, body: impl Into<Bytes>) -> TestResponse {
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.into()))
            .expect("valid test request");
        self.send(request).await
    }
}

#[derive(Debug)]
pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap<HeaderValue>,
    pub body: Bytes,
}

impl TestResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        self.headers.get(&name)?.to_str().ok()
    }

    pub fn body_str(&self) -> &str {
        std::str::from_utf8(&self.body).expect("response body should be utf8 in tests")
    }
}

/// Builder for [`TestGateway`]. `upstream` defaults to an echo handler
/// that mirrors the inbound path and method back as JSON, which is
/// usually what a plugin test wants. Override via [`upstream`] when the
/// plugin's behavior depends on the upstream response shape (e.g. the
/// pricing plugin parses usage from the body).
///
/// [`upstream`]: TestGatewayBuilder::upstream
pub struct TestGatewayBuilder {
    plugins: Vec<Arc<dyn Plugin>>,
    state_backend: Option<Arc<dyn StateBackend>>,
    upstream: MethodRouter,
}

impl Default for TestGatewayBuilder {
    fn default() -> Self {
        Self {
            plugins: Vec::new(),
            state_backend: None,
            upstream: any(echo_handler),
        }
    }
}

impl TestGatewayBuilder {
    pub fn plugin(mut self, plugin: Arc<dyn Plugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    pub fn plugins(mut self, plugins: impl IntoIterator<Item = Arc<dyn Plugin>>) -> Self {
        self.plugins.extend(plugins);
        self
    }

    /// Override the state backend. Defaults to a fresh
    /// [`InMemoryStateBackend`]; the rate-limit plugin (and any other
    /// plugin that owns counter / KV state) shares this with the chain.
    pub fn state_backend(mut self, backend: Arc<dyn StateBackend>) -> Self {
        self.state_backend = Some(backend);
        self
    }

    /// Override the upstream handler. The handler is mounted at both
    /// `/` and `/{*path}` so any request reaches it after the plugin
    /// chain runs.
    pub fn upstream(mut self, upstream: MethodRouter) -> Self {
        self.upstream = upstream;
        self
    }

    pub fn build(self) -> TestGateway {
        let state_backend = self
            .state_backend
            .unwrap_or_else(|| Arc::new(InMemoryStateBackend::new()));
        let cel = Arc::new(CelEvaluator::new());
        let mut chain = PluginChain::new(state_backend, cel);
        for plugin in self.plugins {
            chain.push(plugin);
        }
        let chain_state = PluginChainState::new(Arc::new(chain));
        let router = Router::new()
            .route("/", self.upstream.clone())
            .route("/{*path}", self.upstream)
            .layer(axum::middleware::from_fn_with_state(
                chain_state,
                plugin_chain_middleware,
            ));
        TestGateway { router }
    }
}

/// Default upstream handler: echoes the request method + path back as
/// JSON. Use when the plugin under test doesn't care about response shape.
pub async fn echo_handler(request: Request<Body>) -> axum::response::Response {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let body = format!(r#"{{"method":"{method}","path":"{path}"}}"#);
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("valid echo response")
}

/// Upstream handler that always returns 200 with the supplied body.
/// Useful when a plugin parses the response (pricing, VCR record path).
pub fn fixed_response_handler(body: &'static str) -> MethodRouter {
    any(move || async move {
        axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .expect("valid fixed response")
    })
}

/// Build a [`Request`] with [`Identity`] pre-attached in the extensions —
/// the same shape the auth middleware produces in the real proxy path.
/// Use this when the plugin under test reads `ctx.identity.*` (rate-limit
/// scope keys, tenant-aware VCR, pricing per-tier).
pub fn request_as(identity: Identity, method: Method, path: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("valid test request");
    request.extensions_mut().insert(identity);
    request
}
