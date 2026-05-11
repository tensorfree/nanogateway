//! Plugin chain composition + axum middleware.
//!
//! Two stream-aware phases on the response side:
//! - **`Phase::OnResponseChunk`** — observe each chunk as it streams to
//!   the client. Tee'd via a bounded `mpsc` channel so client-visible
//!   chunks aren't delayed by plugin work.
//! - **`Phase::OnResponseEnd`** — fires once after the stream finishes,
//!   with optional buffered body (when a plugin asked for it).
//!
//! The chain inspects `Plugin::phases()` and `wants_buffered_response()`
//! at startup and picks the cheapest path that satisfies every subscribed
//! plugin: pure passthrough if no plugin subscribes, tee-only if chunk
//! observation is enough, full-buffer if any plugin demands it.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use http::{HeaderName, HeaderValue, StatusCode};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::cel::CelEvaluator;
use crate::ctx::{Identity, RequestCtx, RequestSnapshot, TagMap};
use crate::plugin::{Decision, Phase, Plugin, ResponseBody, ResponseSummary};
use crate::state::StateBackend;

/// Bounded channel depth between the upstream stream + plugin dispatch
/// task and the client. Tight enough to apply backpressure when the
/// client is slow; deep enough to absorb small bursts.
const STREAM_CHANNEL_DEPTH: usize = 8;

/// Cap on buffered-response accumulation when a plugin sets
/// `wants_buffered_response()`. Streaming-style plugins (chunk + end
/// callbacks) never hit this; only opt-in buffering does.
const MAX_BUFFERED_RESPONSE_BYTES: usize = 50 * 1024 * 1024;

/// Ordered list of plugins. Built once at startup (or on config reload);
/// shared via [`Arc`].
pub struct PluginChain {
    plugins: Vec<Arc<dyn Plugin>>,
    state_backend: Arc<dyn StateBackend>,
    cel: Arc<CelEvaluator>,
}

impl PluginChain {
    pub fn new(state_backend: Arc<dyn StateBackend>, cel: Arc<CelEvaluator>) -> Self {
        Self {
            plugins: Vec::new(),
            state_backend,
            cel,
        }
    }

    pub fn push(&mut self, plugin: Arc<dyn Plugin>) {
        self.plugins.push(plugin);
    }

    pub fn state_backend(&self) -> &Arc<dyn StateBackend> {
        &self.state_backend
    }

    pub fn cel(&self) -> &Arc<CelEvaluator> {
        &self.cel
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub fn has_phase(&self, phase: Phase) -> bool {
        self.plugins.iter().any(|p| p.phases().contains(&phase))
    }

    /// `true` if any registered plugin asked for the request body to be
    /// buffered into `ctx.request.body` before [`Phase::PostAuth`] fires.
    pub fn any_wants_buffered_request(&self) -> bool {
        self.plugins.iter().any(|p| p.wants_buffered_request())
    }

    /// `true` if any registered plugin asked for the full response body
    /// to be buffered before [`Phase::OnResponseEnd`] fires.
    pub fn any_wants_buffered_response(&self) -> bool {
        self.plugins.iter().any(|p| p.wants_buffered_response())
    }

    /// Run every plugin registered for the given request-side `phase` in
    /// registration order. Returns the first [`Decision::Respond`] (and
    /// stops the chain), or `None` if every plugin returned
    /// [`Decision::Continue`].
    pub async fn run_phase(&self, ctx: &mut RequestCtx, phase: Phase) -> Option<Decision> {
        for plugin in &self.plugins {
            if !plugin.phases().contains(&phase) {
                continue;
            }
            match plugin.on_request(ctx, phase).await {
                Decision::Continue => continue,
                respond @ Decision::Respond { .. } => {
                    tracing::debug!(
                        plugin = %plugin.id(),
                        ?phase,
                        "plugin short-circuited request"
                    );
                    return Some(respond);
                }
            }
        }
        None
    }

    /// Fan one chunk out to every plugin subscribed to
    /// [`Phase::OnResponseChunk`].
    pub async fn dispatch_response_chunk(&self, ctx: &mut RequestCtx, chunk: &Bytes) {
        for plugin in &self.plugins {
            if plugin.phases().contains(&Phase::OnResponseChunk) {
                plugin.on_response_chunk(ctx, chunk).await;
            }
        }
    }

    /// Fan the end-of-stream summary out to every plugin subscribed to
    /// [`Phase::OnResponseEnd`].
    pub async fn dispatch_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary<'_>) {
        for plugin in &self.plugins {
            if plugin.phases().contains(&Phase::OnResponseEnd) {
                plugin.on_response_end(ctx, summary).await;
            }
        }
    }
}

/// Wraps the plugin chain in an [`arc_swap::ArcSwap`] so hot reload is
/// lock-free at the request hot path. The middleware loads the current
/// chain pointer per request (cheap atomic load); a reloader publishes
/// a new chain via `store`. In-flight requests hold the snapshot they
/// loaded, so a chain replaced mid-flight has its old phases run to
/// completion on the old plugin instances.
#[derive(Clone)]
pub struct PluginChainState {
    pub chain: Arc<arc_swap::ArcSwap<PluginChain>>,
    /// Plugins the binary built outside the TOML factory registry —
    /// today, bearer auth (which takes a live Postgres pool + cache).
    /// Stored here so hot-reload can rebuild the TOML-driven chain and
    /// keep these boot-time plugins in front of every new chain. Empty
    /// when the gateway boots without binary-built plugins.
    pub boot_prepend: Arc<Vec<Arc<dyn Plugin>>>,
}

impl PluginChainState {
    pub fn new(chain: Arc<PluginChain>) -> Self {
        Self {
            chain: Arc::new(arc_swap::ArcSwap::new(chain)),
            boot_prepend: Arc::new(Vec::new()),
        }
    }

    /// Builder for the case where the binary built some plugins outside
    /// the TOML factory registry (e.g. bearer auth from a live Postgres
    /// pool). The list is preserved across hot-reloads.
    pub fn with_boot_prepend(mut self, plugins: Vec<Arc<dyn Plugin>>) -> Self {
        self.boot_prepend = Arc::new(plugins);
        self
    }

    /// Atomically replace the current chain with `next`. Returns the
    /// previously-installed chain (so callers can drop it after the
    /// in-flight grace window if they want to be explicit; usually
    /// just letting it fall out of scope is enough).
    pub fn replace(&self, next: Arc<PluginChain>) -> Arc<PluginChain> {
        self.chain.swap(next)
    }

    /// Snapshot the current chain pointer. Cheap (atomic load); the
    /// middleware uses this once per request and holds the snapshot
    /// for the request's lifetime.
    pub fn current(&self) -> Arc<PluginChain> {
        self.chain.load_full()
    }
}

/// Axum middleware that runs the plugin chain.
///
/// Picks the cheapest response path that satisfies the subscribed plugins:
/// - **No response-side subscribers**: pure passthrough, zero buffer.
/// - **Chunk subscribers only**: tee via bounded channel; client sees
///   chunks live, plugins observe in a background task.
/// - **Any plugin asked for buffered body**: accumulate in `BytesMut`
///   alongside the tee; surface the buffer to `on_response_end`.
pub async fn plugin_chain_middleware(
    State(state): State<PluginChainState>,
    request: Request,
    next: Next,
) -> Response {
    // Snapshot the chain pointer ONCE per request. In-flight requests
    // see a consistent chain even if a reload replaces it mid-flight.
    let chain = state.current();

    if chain.is_empty() {
        return next.run(request).await;
    }

    let (mut parts, body) = request.into_parts();
    let identity = extract_identity(&parts);

    // Buffer the request body if any plugin needs it. Most plugins
    // (rate-limit, auth, overhead) don't; we keep the cheap path cheap.
    let (buffered_body, body_for_upstream): (Option<Bytes>, Body) =
        if chain.any_wants_buffered_request() {
            match axum::body::to_bytes(body, MAX_BUFFERED_RESPONSE_BYTES).await {
                Ok(bytes) => (Some(bytes.clone()), Body::from(bytes)),
                Err(err) => {
                    tracing::error!(error = ?err, "failed to buffer request body");
                    return Response::builder()
                        .status(StatusCode::PAYLOAD_TOO_LARGE)
                        .body(Body::from("request body too large"))
                        .unwrap_or_else(|_| Response::new(Body::empty()));
                }
            }
        } else {
            (None, body)
        };

    let snapshot = RequestSnapshot {
        method: std::mem::take(&mut parts.method),
        // Include query string so plugins observe the *full* request
        // surface — VCR's request-hash must change when query params
        // change. CEL expressions like `request.path == "/foo"` still
        // match when no query is present (path_and_query collapses to
        // just the path).
        path: parts
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_owned())
            .unwrap_or_else(|| parts.uri.path().to_owned()),
        headers: std::mem::take(&mut parts.headers),
        body: buffered_body,
    };
    let mut ctx = RequestCtx {
        identity,
        request: snapshot,
        tags: TagMap::new(),
        state_backend: Arc::clone(chain.state_backend()),
        cel: Arc::clone(chain.cel()),
        pending_extensions: http::Extensions::new(),
    };

    // ---- Phase::PostAuth ----
    if let Some(Decision::Respond {
        status,
        headers,
        body,
    }) = chain.run_phase(&mut ctx, Phase::PostAuth).await
    {
        return build_response_from_body(status, headers, body);
    }

    // Move method + headers back into `parts`. Path mutation isn't
    // propagated in v2.0 (would need URI reconstruction).
    parts.method = ctx.request.method.clone();
    parts.headers = std::mem::take(&mut ctx.request.headers);
    // Merge any plugin-published extensions (e.g. bearer-auth's
    // `RequestApiKeyExtension`) into the request the upstream handler
    // sees. `extend` overwrites by `TypeId` — last writer wins — but in
    // practice each plugin publishes its own distinct type.
    parts.extensions.extend(std::mem::take(&mut ctx.pending_extensions));
    let request = Request::from_parts(parts, body_for_upstream);

    // ---- No response-side subscribers: pure passthrough ----
    let has_chunk_subs = chain.has_phase(Phase::OnResponseChunk);
    let has_end_subs = chain.has_phase(Phase::OnResponseEnd);
    if !has_chunk_subs && !has_end_subs {
        return next.run(request).await;
    }

    // ---- Stream-aware path: tee chunks, optionally buffer ----
    let upstream_resp = next.run(request).await;
    let (resp_parts, resp_body) = upstream_resp.into_parts();

    // Capture status/headers so the background task can hand them to
    // `on_response_end`. Cheap clones; the alternative is wrapping
    // resp_parts in Arc which complicates the response build below.
    let status = resp_parts.status;
    let headers_for_summary = resp_parts.headers.clone();
    let wants_buffer = chain.any_wants_buffered_response();

    // Set up the tee pipeline: upstream chunks → plugin dispatch + tee
    // channel → client body stream. The spawned task holds the chain
    // snapshot it loaded above, so on_response_end fires against the
    // SAME plugin instances on_request did — even if the chain was
    // hot-reloaded mid-stream.
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(STREAM_CHANNEL_DEPTH);
    let chain_for_task = Arc::clone(&chain);
    let mut ctx_for_task = ctx;

    tokio::spawn(async move {
        let mut stream = resp_body.into_data_stream();
        let mut buffered: Option<BytesMut> = wants_buffer.then(BytesMut::new);
        let mut bytes_seen: usize = 0;

        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    bytes_seen = bytes_seen.saturating_add(chunk.len());
                    if has_chunk_subs {
                        chain_for_task
                            .dispatch_response_chunk(&mut ctx_for_task, &chunk)
                            .await;
                    }
                    if let Some(buf) = buffered.as_mut() {
                        if buf.len() + chunk.len() <= MAX_BUFFERED_RESPONSE_BYTES {
                            buf.extend_from_slice(&chunk);
                        } else if !buf.is_empty() {
                            tracing::warn!(
                                cap = MAX_BUFFERED_RESPONSE_BYTES,
                                "buffered response cap reached; truncating for on_response_end"
                            );
                            buffered = None; // stop accumulating
                        }
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        // Client disconnected — finish the dispatch loop
                        // but don't keep pulling from upstream
                        break;
                    }
                }
                Err(err) => {
                    let io_err = std::io::Error::other(format!("upstream stream error: {err}"));
                    let _ = tx.send(Err(io_err)).await;
                    break;
                }
            }
        }

        // Stream finished (cleanly or otherwise). Fire on_response_end.
        if has_end_subs {
            let body_view = buffered.as_ref().map(|b| Bytes::copy_from_slice(b));
            let summary = ResponseSummary {
                status,
                headers: &headers_for_summary,
                bytes_seen,
                body: body_view.as_ref(),
            };
            chain_for_task
                .dispatch_response_end(&mut ctx_for_task, &summary)
                .await;
        }
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    let mut builder = Response::builder().status(resp_parts.status);
    for (k, v) in resp_parts.headers.iter() {
        builder = builder.header(k, v);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn extract_identity(parts: &http::request::Parts) -> Identity {
    parts
        .extensions
        .get::<Identity>()
        .cloned()
        .unwrap_or_default()
}

fn build_response_from_body(
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: ResponseBody,
) -> Response {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let response = match body {
        ResponseBody::Buffered(bytes) => builder.body(Body::from(bytes)),
        ResponseBody::Stream(stream) => builder.body(Body::from_stream(stream)),
    };
    response.unwrap_or_else(|err| {
        tracing::error!(error = ?err, "failed to build plugin response");
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("plugin response build failed"))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use bytes::Bytes;
    use http::{HeaderMap, Method};

    use super::*;
    use crate::cel::CelEvaluator;
    use crate::ctx::{Identity, RequestSnapshot, TagMap};
    use crate::plugin::Plugin;
    use crate::state_memory::InMemoryStateBackend;

    struct TestPlugin {
        id: &'static str,
        phases: &'static [Phase],
        invocations: Arc<AtomicUsize>,
        decision_fn: Box<dyn Fn() -> Decision + Send + Sync>,
    }

    impl TestPlugin {
        fn new(
            id: &'static str,
            invocations: Arc<AtomicUsize>,
            decision_fn: impl Fn() -> Decision + Send + Sync + 'static,
        ) -> Self {
            Self {
                id,
                phases: &[Phase::PostAuth],
                invocations,
                decision_fn: Box::new(decision_fn),
            }
        }

        fn with_phases(mut self, phases: &'static [Phase]) -> Self {
            self.phases = phases;
            self
        }
    }

    #[async_trait]
    impl Plugin for TestPlugin {
        fn id(&self) -> &str {
            self.id
        }
        fn phases(&self) -> &[Phase] {
            self.phases
        }
        async fn on_request(&self, _ctx: &mut RequestCtx, _phase: Phase) -> Decision {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            (self.decision_fn)()
        }
    }

    fn make_chain() -> PluginChain {
        PluginChain::new(
            Arc::new(InMemoryStateBackend::new()),
            Arc::new(CelEvaluator::new()),
        )
    }

    fn make_ctx(chain: &PluginChain) -> RequestCtx {
        RequestCtx {
            identity: Identity::default(),
            request: RequestSnapshot {
                method: Method::GET,
                path: "/p".to_owned(),
                headers: HeaderMap::new(),
                body: None,
            },
            tags: TagMap::new(),
            state_backend: Arc::clone(chain.state_backend()),
            cel: Arc::clone(chain.cel()),
            pending_extensions: http::Extensions::new(),
        }
    }

    #[tokio::test]
    async fn empty_chain_returns_none() {
        let chain = make_chain();
        let mut ctx = make_ctx(&chain);
        assert!(chain.run_phase(&mut ctx, Phase::PostAuth).await.is_none());
    }

    #[tokio::test]
    async fn all_plugins_run_in_registration_order() {
        let mut chain = make_chain();
        let a_calls = Arc::new(AtomicUsize::new(0));
        let b_calls = Arc::new(AtomicUsize::new(0));
        chain.push(Arc::new(TestPlugin::new("a", Arc::clone(&a_calls), || {
            Decision::Continue
        })));
        chain.push(Arc::new(TestPlugin::new("b", Arc::clone(&b_calls), || {
            Decision::Continue
        })));

        let mut ctx = make_ctx(&chain);
        assert!(chain.run_phase(&mut ctx, Phase::PostAuth).await.is_none());
        assert_eq!(a_calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn first_respond_short_circuits_later_plugins() {
        let mut chain = make_chain();
        let a_calls = Arc::new(AtomicUsize::new(0));
        let b_calls = Arc::new(AtomicUsize::new(0));
        chain.push(Arc::new(TestPlugin::new("a", Arc::clone(&a_calls), || {
            Decision::Respond {
                status: StatusCode::TOO_MANY_REQUESTS,
                headers: Vec::new(),
                body: ResponseBody::Buffered(Bytes::from_static(b"from a")),
            }
        })));
        chain.push(Arc::new(TestPlugin::new("b", Arc::clone(&b_calls), || {
            Decision::Continue
        })));

        let mut ctx = make_ctx(&chain);
        let decision = chain.run_phase(&mut ctx, Phase::PostAuth).await;
        assert!(matches!(
            decision,
            Some(Decision::Respond {
                status: StatusCode::TOO_MANY_REQUESTS,
                ..
            })
        ));
        assert_eq!(a_calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn plugin_not_subscribed_is_skipped() {
        let mut chain = make_chain();
        let a_calls = Arc::new(AtomicUsize::new(0));
        let b_calls = Arc::new(AtomicUsize::new(0));
        let no_phases: &'static [Phase] = &[];
        chain.push(Arc::new(
            TestPlugin::new("a", Arc::clone(&a_calls), || Decision::Continue)
                .with_phases(no_phases),
        ));
        chain.push(Arc::new(TestPlugin::new("b", Arc::clone(&b_calls), || {
            Decision::Continue
        })));

        let mut ctx = make_ctx(&chain);
        assert!(chain.run_phase(&mut ctx, Phase::PostAuth).await.is_none());
        assert_eq!(a_calls.load(Ordering::SeqCst), 0);
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn has_phase_reports_subscriptions_correctly() {
        let mut chain = make_chain();
        assert!(!chain.has_phase(Phase::PostAuth));
        assert!(!chain.has_phase(Phase::OnResponseChunk));

        chain.push(Arc::new(TestPlugin::new(
            "a",
            Arc::new(AtomicUsize::new(0)),
            || Decision::Continue,
        )));
        assert!(chain.has_phase(Phase::PostAuth));
        assert!(!chain.has_phase(Phase::OnResponseChunk));
    }
}
