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

use crate::config::manager::ConfigManager;
use crate::core::transport::forward::{Forwarder, HttpForwarder, Response};
use crate::domain::names::{RoutePath, StatusCode};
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

/// The axum app: proxy traffic is the one fallback handler for every method/path
/// (adding *proxy* behavior never touches this — it's a plugin in the chain, not a
/// route here). Plugins' **control-plane** routes mount BESIDE it, each under its own
/// `/api/v1/plugins/<name>` subtree — answered locally, never forwarded. The two
/// roots never overlap, so the fallback still owns everything else.
pub fn app(gateway: LiveGateway, forwarder: Arc<dyn Forwarder>) -> Router {
    // ONE fallback owns everything; it branches on the path. Plugin **management** traffic
    // is dispatched through a router rebuilt from the CURRENT gateway generation per request
    // — so a hot reload that adds/removes a plugin route or changes its authz takes effect
    // live (mounting the bundles once at build froze them at boot — stale after reload).
    // Proxy traffic goes to the chain. (No statically-mounted management route: re-routing
    // an already-matched request into a nested router trips axum's `MatchedPath`.)
    Router::new().fallback(any(handle)).with_state(AppState { gateway, forwarder })
}

/// Dispatch a management request into the CURRENT generation's plugin routes. Rebuilding the
/// sub-router each call is what makes management surfaces reload-correct — and it still names
/// no plugin (it just nests whatever the live gateway contributed). Low-volume admin traffic.
async fn dispatch_management(app: &AppState, req: AxumRequest) -> AxumResponse {
    use tower::ServiceExt;
    let mut mgmt = Router::new();
    {
        let gw = app.gateway.load();
        for bundle in gw.routes() {
            mgmt = mgmt.nest_service(&bundle.prefix, bundle.router);
        }
    } // gateway guard dropped — the bundle routers (Clone) are now owned by `mgmt`
    match mgmt.oneshot(req).await {
        Ok(resp) => resp,
        Err(infallible) => match infallible {},
    }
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
                // Rebuild from the PREVIOUS generation via `reload`, which reuses
                // every plugin instance whose config is unchanged (granular). The
                // server names nothing about what's reused — that's the gateway's
                // concern. A bad config fails the swap: the previous generation stays.
                match live.load().reload(&snapshot) {
                    Ok(g) => {
                        live.store(Arc::new(g));
                        println!("config reloaded — gateway hot-swapped (unchanged plugins reused)");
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
    // Management traffic → the dynamic dispatcher (current generation, reload-correct).
    if req.uri().path().starts_with("/api/v1/plugins/") {
        return dispatch_management(&app, req).await;
    }
    // Proxy traffic → the chain. Load the current gateway generation (hot-swap-safe).
    let request = match to_domain(req).await {
        Ok(request) => request,
        // Ingress rejected the request before the chain ever saw it (e.g. an
        // over-cap body) — return that status cleanly, never a truncated forward.
        Err(response) => return to_axum(response),
    };
    let response = app.gateway.load().serve(request, &*app.forwarder).await;
    to_axum(response)
}

/// axum request → our domain `Request` (method, path, headers, body bytes).
///
/// Fallible at exactly one point: the body read. An over-cap (or failed) body is
/// an ingress rejection (`413`), not a silently-truncated forward — so the result
/// is `Result<Request, Response>` and the caller emits the rejection verbatim.
async fn to_domain(req: AxumRequest) -> Result<Request, Response> {
    let method = map_method(req.method());
    let path = RoutePath::new(req.uri().path());
    // Preserve the query string verbatim — routing keys on the path, but the relay
    // must forward `?api-version=…` etc. (dropping it is silent data loss).
    let query = req.uri().query().map(|q| q.to_string());
    // TODO(headers): non-UTF-8 header *values* are dropped here (`to_str().ok()`).
    // Standard for LLM APIs (header values are ASCII/text), and `Headers` is
    // string-valued so Chapter 2's CEL can read `request.headers[...]` as strings.
    // Making it byte-faithful means a bytes-valued `Headers` + a CEL bridge — defer
    // until a real non-text-header need shows up.
    let headers = Headers::from_iter(
        req.headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str(), v))),
    );
    // Cap the buffered request body — `usize::MAX` is a memory-exhaustion DoS (a large or
    // slow upload buffers without bound). 32 MiB comfortably covers LLM payloads.
    // An over-cap (or otherwise failed) read is a clean `413` at the door: returning the
    // truncated/empty bytes would forward a corrupt body as if it were the client's — the
    // worst outcome (a silently-wrong upstream call). Streaming ingress instead of full
    // buffering is the remaining TODO; it rides this same `to_domain` seam.
    const MAX_REQUEST_BODY: usize = 32 * 1024 * 1024;
    let bytes = match axum::body::to_bytes(req.into_body(), MAX_REQUEST_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Err(Response::unary(
                StatusCode(413),
                b"request body exceeds the gateway's ingress limit".to_vec(),
            ));
        }
    };
    Ok(Request { method, path, query, headers, body: ReqBody(bytes.to_vec()) })
}

/// our streaming `Response` → axum response: status + the relayed upstream
/// headers (content-type, request-id, …) + the body streaming as chunks arrive.
///
/// Builds infallibly — a relayed header axum can't represent is SKIPPED, never
/// `.expect`-panicked on the request path (egress must not be more fragile than
/// ingress, which already tolerates such headers).
fn to_axum(response: Response) -> AxumResponse {
    let status = axum::http::StatusCode::from_u16(response.status.get())
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    // The body already yields `io::Result<Vec<u8>>` chunks — axum turns an `Err` into a
    // broken stream (the client sees a truncated connection), which is exactly the signal
    // a mid-stream upstream failure should produce, not a clean 200.
    let body = Body::from_stream(response.body);
    let mut resp = AxumResponse::new(body);
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    for (name, value) in response.headers.iter() {
        if let (Ok(n), Ok(v)) = (
            axum::http::HeaderName::try_from(name),
            axum::http::HeaderValue::try_from(value),
        ) {
            headers.append(n, v); // append, not insert — preserve repeated headers
        }
        // else: a header value/name the wire can't carry — dropped, not fatal.
    }
    resp
}

// TODO(method): the `_` arm maps an unmappable verb (CONNECT/TRACE/extension) to
// POST rather than rejecting it 405. Harmless for the documented surface (LLM
// traffic is GET/POST; the other five are mapped explicitly), but a proper fix is
// a fallible map + a 405 path — wire it when a non-{GET,POST,…} verb is real.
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
