//! The inbound HTTP server — the ONE axum-level piece. Everything else is OURS:
//! a single handler receives the request, runs the gateway chain
//! (`Gateway::serve` = evaluate the plugin DAG → execute the terminal Action),
//! and streams the response back.
//!
//! The server knows about the **chain** and nothing else — never about any
//! individual plugin. It runs `Gateway::serve` and streams the result; which
//! plugins are in the chain, and what state they keep, is invisible from here.
//! `main` boots it with a live `HttpForwarder`; tests boot the *same* server with
//! a `RecordingForwarder` so no network is touched.

use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::extract::{Request as AxumRequest, State};
use axum::response::Response as AxumResponse;
use axum::routing::any;
use axum::Router;
use futures::StreamExt;

use crate::config::manager::ConfigManager;
use crate::core::transport::forward::{Forwarder, HttpForwarder, Response};
use crate::domain::names::RoutePath;
use crate::domain::request::{Body as ReqBody, Headers, Method, Request};
use crate::gateway::Gateway;

/// The live gateway, hot-swappable: the config-event loop stores a new one on
/// reload; each request loads the current generation (lock-free).
pub type LiveGateway = Arc<ArcSwap<Gateway>>;

#[derive(Clone)]
struct AppState {
    gateway: LiveGateway,
    forwarder: Arc<dyn Forwarder>,
}

/// The axum app: one fallback handler for every method/path. Adding gateway
/// behavior never touches this — it's a plugin in the chain, not a route here.
pub fn app(gateway: LiveGateway, forwarder: Arc<dyn Forwarder>) -> Router {
    Router::new()
        .fallback(any(handle))
        .with_state(AppState { gateway, forwarder })
}

/// Bind and serve forever. `main` passes the hot-swappable gateway + a live
/// `HttpForwarder`; tests pass a fixed gateway + a recording forwarder (no network).
pub async fn serve(
    gateway: LiveGateway,
    forwarder: Arc<dyn Forwarder>,
    addr: &str,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("gateway listening on {}", listener.local_addr()?);
    axum::serve(listener, app(gateway, forwarder)).await?;
    Ok(())
}

/// The running gateway: created from a `ConfigManager` (DI), it builds the
/// gateway via the factory, hot-reloads itself on every config event, and
/// serves. This is what `main` wires up in three lines.
pub struct GatewayServer {
    gateway: LiveGateway,
    forwarder: Arc<dyn Forwarder>,
}

impl GatewayServer {
    /// Build the initial gateway from the first config event, then wire
    /// hot-reload: each later event rebuilds via the factory and hot-swaps the
    /// live gateway (a bad config is rejected; the previous generation stays).
    pub async fn create(config: Box<dyn ConfigManager>) -> anyhow::Result<Self> {
        let mut events = config.subscribe();
        let first = events
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("config manager produced no config"))?;

        let gateway: LiveGateway = Arc::new(ArcSwap::from_pointee(Gateway::from_config(&first)?));

        let live = gateway.clone();
        tokio::spawn(async move {
            while let Some(snapshot) = events.recv().await {
                // Rebuild from the PREVIOUS generation via `reload`, which carries
                // its persistent plugin state forward. The server names nothing
                // about what's persisted — that's the gateway's concern. A bad
                // config fails the swap: the previous generation stays live.
                match live.load().reload(&snapshot) {
                    Ok(g) => {
                        live.store(Arc::new(g));
                        println!("config reloaded — gateway hot-swapped (plugin state preserved)");
                    }
                    Err(e) => eprintln!("config REJECTED (previous gateway stays live): {e}"),
                }
            }
        });

        Ok(Self { gateway, forwarder: Arc::new(HttpForwarder::new()) })
    }

    /// Serve over HTTP, forever. (Graceful drain on reload is a later refinement.)
    pub async fn start(self, addr: &str) -> anyhow::Result<()> {
        serve(self.gateway, self.forwarder, addr).await
    }
}

async fn handle(State(app): State<AppState>, req: AxumRequest) -> AxumResponse {
    let request = to_domain(req).await;
    // Load the current gateway generation (hot-swap-safe), run the chain.
    let response = app.gateway.load().serve(request, &*app.forwarder).await;
    to_axum(response)
}

/// axum request → our domain `Request` (method, path, headers, body bytes).
async fn to_domain(req: AxumRequest) -> Request {
    let method = map_method(req.method());
    let path = RoutePath::new(req.uri().path());
    let headers = Headers::from_iter(
        req.headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str(), v))),
    );
    let bytes = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default();
    Request { method, path, headers, body: ReqBody(bytes.to_vec()) }
}

/// our streaming `Response` → axum response (chunks flow as they arrive).
fn to_axum(response: Response) -> AxumResponse {
    let status = axum::http::StatusCode::from_u16(response.status.get())
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    let body = Body::from_stream(response.body.map(Ok::<Vec<u8>, std::io::Error>));
    AxumResponse::builder().status(status).body(body).expect("valid response")
}

fn map_method(m: &axum::http::Method) -> Method {
    match *m {
        axum::http::Method::GET => Method::Get,
        axum::http::Method::PUT => Method::Put,
        axum::http::Method::PATCH => Method::Patch,
        axum::http::Method::DELETE => Method::Delete,
        axum::http::Method::HEAD => Method::Head,
        axum::http::Method::OPTIONS => Method::Options,
        _ => Method::Post,
    }
}
