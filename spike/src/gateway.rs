//! Chapter 1 — the passthrough **Gateway**, which is just the real engine.
//!
//! There is no toy and no second code path. The gateway holds a `Composer` and:
//!
//!   * [`Gateway::evaluate`] — build a context from the request, let the
//!     `Composer` resolve the plugin chain, run it through the `Pipeline`, and
//!     return the **terminal Action** (+ the resolved chain). NO execution, NO
//!     server. This is the body the HTTP server runs, and the test calls the
//!     very same function — that's the whole "inside" story.
//!   * [`Gateway::serve`] — `evaluate`, then **execute** the terminal Action
//!     (relay a `Forward` through a `Forwarder`). This is what the HTTP server
//!     does on top: receive request → evaluate chain → execute the end Action.
//!
//! Chapter 1 runs the chain with a single plugin (`relay`). Later chapters add
//! plugins to the *same* chain — the engine never changes.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::StreamExt;

use crate::config::manager::ConfigSnapshot;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, ReactiveAction};
use crate::core::runtime::composer::{Composer, Composition};
use crate::core::runtime::context::{
    ActionContext, AttemptRecord, CollectedResponse, Deadline, DispatchAttempt, DispatchPlan,
    DispatchTrace, FanOutCandidate, FanOutTrace, RedispatchOnReject,
};
use crate::core::runtime::effector::{Annotations, Effector};
use crate::core::runtime::routing::{RoutePlan, RoutingState, RoutingView};
use crate::core::runtime::executor::{Executor, LiveExecutor, RecordingExecutor, StepLog};
use crate::core::runtime::middleware::Middleware;
use crate::core::runtime::pipeline::Pipeline;
use crate::core::runtime::services::Services;
use crate::core::transport::forward::{BodyStream, Forwarder, Response};
use crate::domain::names::{CallId, MiddlewareName, Reason, RoutePath, StatusCode};
use crate::domain::request::Request;
use crate::plugins::{PluginDeps, PluginParts, RouteBundle};
use crate::providers::ProviderResolver;

/// The outcome of evaluating the chain: the terminal Action, the resolved plugin
/// chain (the path), and the **final request** — the same request the chain ran
/// on, after any mutations (e.g. a credential plugin injecting a header). `serve`
/// forwards *this* request; the request is moved through, never cloned.
pub struct Decision {
    pub action: ReactiveAction,
    /// The request's evaluated path through the plugin DAG — the middleware
    /// *names* that fired, in order, ending at the terminal Action. A projection
    /// of [`Decision::steps`] (the names, de-duplicated). Cheap to assert when you
    /// only care *which* middlewares ran.
    pub chain: Vec<MiddlewareName>,
    /// The full **decision trace**: every Action the chain produced, in order,
    /// each tagged with the middleware that produced it (`Action::middleware`).
    /// This is the most precise view — not just *which* middleware ran but *what
    /// it decided* at its Stage: `auth` emits a `ContextUpdate::Identity{…}`
    /// ("who is calling"), a credential plugin emits `RewriteCall{…}` (inject the
    /// upstream key), `relay` emits the terminal `Forward{…}` / `Reject{…}`. A
    /// test (or a scenario) can assert the Action at any stage, not only the end.
    pub steps: Vec<Action>,
    pub request: Request,
    /// The annotations the chain left, carried to the execution-plane effectors
    /// (F33). `serve` passes these through opaquely — e.g. the recorder's effector
    /// reads its "record under this key" marker here. The executor reads none.
    pub annotations: Annotations,
}

/// One built plugin: the instance (its `PluginParts` — middlewares + effectors,
/// holding the plugin's own state) plus the **fingerprint** of the config it was
/// built from. On reload, an unchanged fingerprint means "reuse this instance" —
/// so the plugin keeps its state because it keeps its *self*, no side-bag.
struct BuiltPlugin {
    fingerprint: String,
    parts: Arc<PluginParts>,
}

/// The active plugin instances of one generation, keyed by name — the unit a reload
/// diffs (reuse on matching fingerprint, rebuild otherwise). Aliased so the concrete
/// container never leaks into signatures (no naked `BTreeMap<…>` at call sites).
type BuiltPlugins = BTreeMap<MiddlewareName, BuiltPlugin>;

/// An opaque identity for a built plugin instance — the address of its `Arc`.
/// Two generations that REUSED the same instance share an id; a rebuilt instance
/// gets a new one. This is the introspection a test uses to prove reload is
/// granular: "only the plugin whose config changed got a new instance."
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PluginInstanceId(pub usize);

/// The gateway: a `Composer` plus the plugin instances it was built from. Built
/// from config; on hot reload, rebuilt **granularly** — only the plugins whose
/// config changed are re-instantiated; the rest are reused as-is (state and all).
/// Per-process monotonic call counter → unique `CallId` per request (the audit
/// correlation key). A distributed deployment would use a ULID / inbound trace id.
static CALL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Mint the LOGICAL call id for one request — `call-{seq}-{route}`. Minted ONCE per request (by
/// `serve` / `evaluate`) and shared across every attempt; the per-attempt index lives on
/// `ActionContext::attempt`. A distributed deployment would seed this from an inbound trace id / ULID.
fn mint_call_id(route: &RoutePath) -> CallId {
    let seq = CALL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    CallId::new(format!("call-{seq}-{route}"))
}

pub struct Gateway {
    composer: Composer,
    /// The active plugins, keyed by name, each with the fingerprint it was built
    /// from. A reload diffs new fingerprints against these to decide reuse vs
    /// rebuild. The gateway names none of them — generic, string-keyed.
    built: BuiltPlugins,
    /// The execution-plane effectors (F33) the active plugins contributed.
    /// `serve` dispatches terminal Shortcuts + post-forward side effects to these,
    /// so the executor names no plugin (record/replay is an effector, not a branch).
    effectors: Vec<Arc<dyn Effector>>,
    /// The control-plane **management routes** the active plugins contributed. The
    /// server mounts each under its prefix beside the proxy fallback; the gateway
    /// names no plugin (it just collects what each contributed).
    routes: Vec<RouteBundle>,
    /// Response-transform-plane parts the active plugins contributed. `serve` runs the ones
    /// that `applies` to a call to produce the delivery bytes (e.g. translation re-serializing
    /// to the client's format) — it holds no wire knowledge, just runs what was contributed.
    transformers: Vec<std::sync::Arc<dyn crate::core::runtime::effector::ResponseTransformer>>,
    /// Selection-plane parts (best-of-N reconcilers) the active plugins contributed. `execute_fanout`
    /// runs the applicable one to pick the winner among the N concurrently-collected answers.
    selectors: Vec<std::sync::Arc<dyn crate::core::runtime::effector::Selector>>,
    /// Routing-plane parts (where a call goes) the active plugins contributed. `serve` runs them
    /// at ONE defined point — after `resolve` set the primary, before any dial — over a scoped
    /// `RoutingView`, and executes the first `RoutePlan` produced (fallback chain or fan-out).
    /// First non-`None` wins, in assembly order; none → a plain single dispatch.
    routing: Vec<std::sync::Arc<dyn crate::core::runtime::routing::RoutingStrategy>>,
    /// Admission-plane parts (accept/reject before the pipeline) the active plugins contributed.
    /// `serve` runs them at the very top — before identity — and holds any returned slot for the
    /// request's lifetime (RAII release). The concurrency cap rides this; a fire-once middleware
    /// can't hold a request-spanning slot.
    admission: Vec<std::sync::Arc<dyn crate::core::runtime::admission::AdmissionController>>,
    /// Optional **observation seam**: if set, every served call records its executed
    /// Actions into a shared log AND fires a completion `Notify` when post-effect finishes.
    /// Because post-effect now runs **asynchronously** (the response returns to the client
    /// the instant the upstream is done; post-effect is a background callback), an observer
    /// can't read the steps the moment `serve` returns — it drains the body, then awaits
    /// `done`, then reads `steps`. Same shared-`Arc` trick `RecordingForwarder` uses, so it
    /// works in-process and across a socket. Default `None` (production fires nothing and
    /// records nothing extra). Single-request semantics, like `RecordingForwarder::dialed`.
    /// This is the seam a real `audit` plugin would formalize (roadmap: audit emission).
    observed: Option<Observed>,
    /// **Catch-all proxy** (`catch_all` config): when set, a route no provider owns is
    /// forwarded verbatim here instead of 404'd. `None` = the default (404 — front only known
    /// providers). An ungoverned passthrough runs NO plugin chain; known-provider routes are unaffected.
    catch_all: Option<crate::domain::names::Hostname>,
}

/// The test/audit observation seam: where to record a served call's Actions, and how to
/// learn its (asynchronous) post-effect pass has completed.
struct Observed {
    steps: StepLog,
    done: std::sync::Arc<tokio::sync::Notify>,
}

impl Gateway {
    /// Build the gateway from config — the one engine builder, the factory the
    /// config-event system calls. Returns `Err` on an invalid config (unknown
    /// provider, missing/circular Capability) — graceful validation, no panic.
    ///
    /// Forwarding is the floor, so it's implicit: with no `[plugins.*]` blocks
    /// configured, the chain is just `resolve` → `relay` (the Chapter-1 one-liner).
    pub fn from_config(cfg: &ConfigSnapshot) -> anyhow::Result<Self> {
        // First build: no prior generation, secrets from the real environment.
        Self::build(cfg, None, crate::credentials::EnvSource::Process)
    }

    /// Build with an explicit env source for secret values — tests pass a `Fixed`
    /// map so credential scenarios resolve deterministically without touching the
    /// process environment.
    pub fn from_config_with_env(
        cfg: &ConfigSnapshot,
        env: crate::credentials::EnvSource,
    ) -> anyhow::Result<Self> {
        Self::build(cfg, None, env)
    }

    /// Rebuild from a new config, **reusing every plugin instance whose config is
    /// unchanged** (FINDING F39). The gateway fingerprints each active plugin's
    /// config inputs and compares against the prior generation: a match reuses the
    /// existing instance (its state lives IN the instance, so it survives for
    /// free); a difference rebuilds just that plugin. No side-bag, no wholesale
    /// teardown. The hot-reload loop just calls `prev.reload(cfg)` and names
    /// nothing about what changed — the diff is generic, keyed by fingerprint.
    pub fn reload(&self, cfg: &ConfigSnapshot) -> anyhow::Result<Self> {
        Self::build(cfg, Some(&self.built), crate::credentials::EnvSource::Process)
    }

    /// Build a generation, reusing instances from `prev` whose fingerprint matches.
    /// Private: the only entry points are `from_config` (fresh) and `reload`.
    ///
    /// The composition root inserts the gateway's own BUSINESS-DOMAIN services (provider
    /// resolver, auth, authz, credentials) into a generic typed `Services` bag; a plugin
    /// fetches what it needs by type. The gateway names no plugin's own service.
    fn build(
        cfg: &ConfigSnapshot,
        prev: Option<&BuiltPlugins>,
        env: crate::credentials::EnvSource,
    ) -> anyhow::Result<Self> {
        // R13: an ungoverned catch-all is a footgun (no auth/audit/limits on the passthrough), so
        // it demands an explicit second acknowledgement — fail the build rather than silently run a
        // raw open proxy. When legitimately enabled, mark it loudly at startup.
        if let Some(host) = &cfg.catch_all {
            if !cfg.allow_ungoverned_catch_all {
                anyhow::bail!(
                    "config: `catch_all = \"{}\"` runs an UNGOVERNED passthrough (no auth/audit/limits) \
                     — set `allow_ungoverned_catch_all = true` to acknowledge, or remove `catch_all`",
                    host.as_str()
                );
            }
            eprintln!(
                "[config] WARNING: ungoverned catch-all proxy ENABLED → unmatched routes forward verbatim to {} \
                 with NO plugin chain (no auth, no audit, no limits)",
                host.as_str()
            );
        }
        let resolver = ProviderResolver::from_mounts(&cfg.providers)?;

        // The gateway's own (business-domain) services. A plugin reads what it needs by type.
        let mut services = Services::new();
        services.insert(Arc::new(resolver));
        // The mounted providers, as a service — plugins that attach per-provider
        // (e.g. `auth` reading `[providers.<name>.plugins.auth]`) read them by
        // type. The gateway stays plugin-agnostic: generic config in, names no plugin.
        services.insert(Arc::new(cfg.providers.clone()));
        // The Wire Format Registry, as a service — `resolve` delegates model
        // extraction to the provider's format adapter through it (a different
        // interface than transport/routing), and the `translate` plugin fetches it
        // to do parse/serialize. Generic registry; names no plugin. `serve` keeps NO
        // handle: wire conversion is a plugin concern, not a dispatch concern.
        services.insert(Arc::new(crate::wire::default_registry()));
        // The Auth service, as a service — its in-memory store seeded from the
        // `[users]` directory, its cache built from `[auth.cache]` (selected like any
        // other backend). Authenticator plugins (`apikey`, `idp`) `require` it and
        // resolve credentials against it via an opaque `AuthKey`; the composition root
        // names no plugin, just builds the shared directory + cache from generic config.
        let store = crate::auth::seed_in_memory(&cfg.users);
        let cache: Arc<dyn crate::auth::ContextCache> =
            Arc::from(crate::auth::cache::build(&cfg.auth.cache)?);
        let auth = crate::auth::AuthService::with_cache(Arc::new(store), cache);
        services.insert(Arc::new(auth));
        // The Auth**z** engine — the ONE authorization mechanism, built from top-level
        // `[authz]` and shared by both planes: the proxy `authorize` middleware
        // (Llm targets) and the management-route guards (Management targets) hold the
        // same engine. Composition root builds it from generic config; names no plugin.
        let authz = crate::auth::AuthzEngine::from_config(&cfg.authz.rules)?;
        services.insert(Arc::new(authz));
        // The Credentials service — the gateway's upstream keys. Built from
        // `[[credentials]]` + the env source; each rule's default key schema comes from
        // its provider (Anthropic `x-api-key`, OpenAI `Bearer`), resolved here via the
        // provider registry so the store stays provider-agnostic.
        let registry = crate::providers::registry();
        let store = crate::credentials::ConfiguredCredentialStore::build(
            &cfg.credentials,
            env,
            |provider| match registry.build(&crate::providers::ProviderKey(provider.to_string())) {
                Ok(p) => {
                    let s = p.credential_schema();
                    (s.header, s.format)
                }
                // Unknown provider in a rule → default Bearer; the build of the route
                // surface separately fails fast on an unknown provider.
                Err(_) => ("authorization".to_string(), "Bearer {key}".to_string()),
            },
        )?;
        services.insert(Arc::new(crate::credentials::Credentials::new(Arc::new(store))));

        // The active plugin set is DERIVED from config presence, never written as
        // an `enable` list: a plugin is on because its block exists —
        // `[plugins.<name>]` (global) or `[providers.<p>.plugins.<name>]` (scoped),
        // collected by `ConfigSnapshot::active_plugins`. On top, `resolve` + `relay`
        // are the automatic floor (ingress → effect); the gateway applies it via
        // `with_floor`, so it derives the same set and names nothing.
        let snapshot = cfg.with_floor(&["resolve", "relay"]);
        let deps = PluginDeps { services, plugins: snapshot.plugins.clone() };
        let registry = crate::plugins::registry();

        // GRANULAR REBUILD. For each active plugin: fingerprint the config it
        // depends on; if the prior generation built the same plugin from the same
        // fingerprint, REUSE that instance (its state rides along); otherwise build
        // it fresh. A removed plugin is simply absent here — its old instance drops
        // when the last in-flight call on the prior generation releases it (MVCC).
        let mut built: BuiltPlugins = BTreeMap::new();
        let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::new();
        let mut effectors: Vec<Arc<dyn Effector>> = Vec::new();
        let mut routes: Vec<RouteBundle> = Vec::new();
        let mut transformers: Vec<Arc<dyn crate::core::runtime::effector::ResponseTransformer>> = Vec::new();
        let mut selectors: Vec<Arc<dyn crate::core::runtime::effector::Selector>> = Vec::new();
        let mut routing: Vec<Arc<dyn crate::core::runtime::routing::RoutingStrategy>> = Vec::new();
        let mut admission: Vec<Arc<dyn crate::core::runtime::admission::AdmissionController>> = Vec::new();
        // The configured-active set, expanded to its transitive plugin-dependency closure (e.g.
        // `otel` pulls in `unified`). Declared by each plugin's `declare_dependencies`; resolved
        // here so the operator never wires a producer by hand.
        for name in registry.resolve_active(snapshot.active_plugins()) {
            let fingerprint = registry.fingerprint(&name, &snapshot)?;
            let reused = prev
                .and_then(|p| p.get(&MiddlewareName::new(name.as_str())))
                .filter(|b| b.fingerprint == fingerprint);
            let parts = match reused {
                Some(b) => b.parts.clone(),
                None => Arc::new(registry.build(&name, &deps)?),
            };
            middlewares.extend(parts.middlewares.iter().cloned());
            effectors.extend(parts.effectors.iter().cloned());
            routes.extend(parts.routes.iter().cloned());
            transformers.extend(parts.response_transformers.iter().cloned());
            selectors.extend(parts.selectors.iter().cloned());
            routing.extend(parts.routing.iter().cloned());
            admission.extend(parts.admission.iter().cloned());
            built.insert(MiddlewareName::new(name.as_str()), BuiltPlugin { fingerprint, parts });
        }

        let composer = Composer::compose(&snapshot, middlewares, effectors.clone())?;
        Ok(Self {
            composer,
            built,
            effectors,
            routes,
            transformers,
            selectors,
            routing,
            admission,
            observed: None,
            catch_all: cfg.catch_all.clone(),
        })
    }

    /// The active plugins and their instance identities — introspection for proving
    /// reload is granular. After a reload, a plugin whose config was unchanged has
    /// the SAME id; one whose config changed has a new id. (`reload` is the one
    /// behavior tested in Rust rather than a scenario — this is how.)
    pub fn plugin_instances(&self) -> BTreeMap<MiddlewareName, PluginInstanceId> {
        self.built
            .iter()
            .map(|(name, b)| (name.clone(), PluginInstanceId(Arc::as_ptr(&b.parts) as *const () as usize)))
            .collect()
    }

    /// The control-plane management routes the active plugins contributed — the
    /// server mounts each under its prefix beside the proxy fallback. Names no plugin.
    pub fn routes(&self) -> Vec<RouteBundle> {
        self.routes.clone()
    }

    /// Evaluate the plugin chain for a request → the terminal Action + the
    /// resolved chain. No execution, no server — the inside view, and the exact
    /// PRE-effect work the HTTP server does before executing. (The post-effect
    /// plane — usage, audit — runs in `serve`, once an answer exists.)
    pub async fn evaluate(&self, req: Request) -> Decision {
        let call_id = mint_call_id(&req.path);
        let mut ev = self.evaluate_inner(req, None, call_id, 0).await;
        // Take the (possibly-mutated) request back out — the decision view owns it.
        let request = ev.ctx.request.take().expect("request was set");
        Decision { action: ev.action, chain: ev.chain, steps: ev.steps, request, annotations: ev.annotations }
    }

    /// The shared PRE-effect evaluation. Both `evaluate` (decision view, drops the
    /// live state) and `serve` (keeps `ctx` + the frozen composition for the
    /// post-effect pass) run this — the same chain, one place.
    ///
    /// `forced` pre-seeds the dispatch target: on a fallback re-dispatch the dispatcher passes
    /// the attempt's `DispatchAttempt`, which seeds `ctx.upstream`/`ctx.model` BEFORE the chain
    /// runs, so `resolve` honors it (idempotent resolution) and every target-sensitive plugin
    /// downstream — authz, credentials, translate, timeout — re-evaluates against the fallback
    /// target. `None` → resolve from the route as usual (the primary attempt).
    async fn evaluate_inner(
        &self,
        req: Request,
        forced: Option<DispatchAttempt>,
        call_id: CallId,
        attempt: u32,
    ) -> Evaluated {
        let route = req.path.clone();

        // Move the request INTO the context — the chain is `func(ctx)->Action` and may read or
        // mutate it. No clone. The `call_id` is the LOGICAL request id, minted ONCE by the caller
        // (`serve`/`evaluate`) and SHARED across every attempt of this request — the audit/billing
        // correlation key. `attempt` is the per-attempt index (`0` = primary; `1..` = fallback
        // re-dispatch or fan-out candidate), so each governed attempt stays distinct under the one
        // logical id. (A distributed deployment seeds `call_id` from a ULID / trace id; the local
        // counter is the spike's stand-in.)
        let mut ctx = ActionContext::new(call_id, route.clone());
        ctx.attempt = attempt;
        ctx.request = Some(req);
        // A forced fallback target wins over route resolution (see `resolve`): seed it now.
        if let Some(attempt) = forced {
            ctx.upstream = Some(attempt.upstream);
            ctx.model = attempt.model;
        }

        // No composition for this route → no provider serves it. Default: 404 (the gateway fronts
        // only providers it knows). Opt-in `catch_all`: forward the request verbatim to the
        // configured host instead — a plain reverse proxy for unmatched routes, with NO plugin
        // chain (an ungoverned raw forward). A forced fallback attempt always has a known target,
        // so it never reaches here.
        if self.composer.base_composition(&route).is_none() {
            return match &self.catch_all {
                Some(host) => Evaluated::catch_all_forward(ctx, host.clone(), route),
                None => {
                    Evaluated::rejected(ctx, StatusCode(404), format!("no provider serves {route}"))
                }
            };
        }

        let executor = RecordingExecutor::new();
        let composition =
            match Pipeline::new(self.composer.clone()).run_pre_effect(&mut ctx, &executor).await {
                Ok((_outcome, composition)) => composition,
                // A chain error (e.g. an unmet declared read) is a 500 — graceful,
                // never a panic on the request path.
                Err(e) => {
                    return Evaluated::rejected(ctx, StatusCode(500), format!("chain error: {e}"));
                }
            };

        // The full decision trace: every Action the chain produced, in order, each
        // tagged with its middleware. `chain` and the terminal `action` are both
        // projections of it.
        let steps = executor.recorded();

        // The CHAIN is the request's PATH through the plugin DAG — the evaluated
        // Action sequence, in order — NOT the DAG's static shape.
        let mut chain: Vec<MiddlewareName> = Vec::new();
        for a in &steps {
            let name = MiddlewareName::new(a.middleware);
            if chain.last() != Some(&name) {
                chain.push(name);
            }
        }

        // The terminal Action the path ended at (Forward / Reject / Fulfill).
        let action = steps
            .iter()
            .find_map(|a| match &a.kind {
                ActionKind::Reactive(r) if is_terminal(r) => Some(r.clone()),
                _ => None,
            })
            .unwrap_or(ReactiveAction::Reject {
                status: StatusCode(500),
                reason: Reason::new("chain produced no terminal action"),
            });

        // CLONE the chain's annotations for the decision view, but LEAVE them on
        // `ctx` — the post-effect plane reads them too (e.g. the recorder's
        // "record under this key" marker).
        let annotations = ctx.annotations.clone();
        Evaluated { action, chain, steps, annotations, ctx, composition: Some(composition) }
    }

    /// Evaluate, then EXECUTE — what the HTTP server does. `serve` performs the two
    /// built-in terminals (`Reject`, `Forward`) and dispatches plugin Shortcuts to
    /// effectors; then it **tees the response once** and, at end-of-stream, runs the
    /// generic POST-effect pass on the same resolved chain. `serve` names no plugin:
    /// usage/audit/recorder are just middlewares the composed chain carries.
    pub async fn serve(&self, req: Request, forwarder: &dyn Forwarder) -> Response {
        // The bounded, NON-recursive re-dispatch loop (Chapter 10). Attempt 0 is the primary
        // (resolved from the route); attempts 1.. are the fallback targets from the
        // `DispatchPlan` the chain produced. EVERY attempt re-runs the WHOLE pipeline from the
        // PRISTINE request (`original.clone()`) with the attempt's target forced — so
        // authz/credentials/translate/timeout all re-key on it, and nothing carries over the
        // prior attempt's mutated wire request. This is the difference from a naked retry: the
        // fallback is fully governed. Cycle-safe by construction: the plan is captured ONCE,
        // finite, and walked left-to-right (re-emitted plans on later attempts are ignored).
        let original = req;
        // ADMISSION — the earliest gate, BEFORE the pipeline and before identity (CONTROL-MODEL.md
        // §1). Each controller accepts (optionally handing back a slot) or rejects at the door. A
        // rejection returns immediately; accepted slots (e.g. a concurrency permit) are HELD for the
        // dispatch AND attached to the returned body (`Response::hold`), so they release on the
        // body's EOF/drop — not at headers (R3). A long SSE keeps counting as in-flight until its
        // last byte. (RAII release; the one thing a fire-once middleware can't do.)
        let mut admission_slots: Vec<crate::core::runtime::admission::AdmissionSlot> = Vec::new();
        for controller in &self.admission {
            match controller.admit(&original).await {
                crate::core::runtime::admission::Admit::Accepted(slot) => {
                    admission_slots.extend(slot);
                }
                crate::core::runtime::admission::Admit::Rejected { status, reason } => {
                    return Response::unary(status, reason.as_str().as_bytes().to_vec());
                }
            }
        }
        // The LOGICAL call id — minted ONCE here and shared across every attempt of this request
        // (sequential fallback re-dispatches AND fan-out candidates). Per-attempt distinction is
        // the `attempt` index threaded into each governed attempt.
        let call_id = mint_call_id(&original.path);
        // Run the (sequential or fan-out) dispatch, then HOLD the admission slot(s) to the body's
        // EOF — not just to headers — so a long stream keeps counting as in-flight until its last
        // byte (R3). For a unary error/rejection the body drains immediately, so the slot releases
        // at once; there's no behavioral cost to always wrapping.
        let response = self.dispatch_loop(original, forwarder, call_id).await;
        if admission_slots.is_empty() {
            response
        } else {
            response.hold(admission_slots)
        }
    }

    /// The bounded re-dispatch loop (sequential fallback) + fan-out hand-off, AFTER admission. Split
    /// out of `serve` so the admission slots `serve` holds can be attached to the RETURNED body (held
    /// to EOF), rather than dropped when this returns at headers.
    async fn dispatch_loop(&self, original: Request, forwarder: &dyn Forwarder, call_id: CallId) -> Response {
        let mut plan: Option<DispatchPlan> = None;
        let mut attempt_idx: usize = 0;
        // The decision trace — one record per attempt (target + upstream + outcome). Emitted on
        // the observe seam at the terminal, alongside the wire-level dial log.
        let mut trace: Vec<AttemptRecord> = Vec::new();
        loop {
            // attempt 0 → no override (route); attempt N → the (N-1)th planned candidate.
            let forced = attempt_idx
                .checked_sub(1)
                .and_then(|i| plan.as_ref().and_then(|p| p.candidates.get(i).cloned()));
            // Evaluate the attempt (NO dial yet) so we can read the plan and pick the execution
            // shape before dialing.
            let mut attempt =
                self.evaluate_attempt(original.clone(), forced, call_id.clone(), attempt_idx as u32).await;
            let log = self.observed.as_ref().map(|o| o.steps.clone());
            let done = self.observed.as_ref().map(|o| o.done.clone());
            // Decide the route ONCE, from the primary attempt — run the contributed
            // `RoutingStrategy`s over a scoped `RoutingView` (NOT by reading a plan off the
            // context). Later attempts re-resolve but we IGNORE any new plan → bounded, no cycles.
            if attempt_idx == 0 {
                match self.decide_route(&attempt.ctx).await {
                    // A FAN-OUT plan selects the parallel strategy — a DIFFERENT execution shape, so
                    // `serve` hands off to `execute_fanout` (the engine picks strategy by plan TYPE,
                    // not by product name). The primary is NOT dialed here (we branch BEFORE the
                    // dial), so all candidates — including the primary — start the race together;
                    // nothing gets a sequential head start.
                    Some(RoutePlan::FanOut(fanout)) => {
                        let mut targets: Vec<DispatchAttempt> = Vec::with_capacity(1 + fanout.candidates.len());
                        if let Some(u) = attempt.ctx.upstream.as_ref() {
                            targets.push(DispatchAttempt { upstream: u.clone(), model: attempt.ctx.model.clone() });
                        }
                        targets.extend(fanout.candidates.iter().cloned());
                        return self
                            .execute_fanout(original, targets, fanout.reconciliation, forwarder, call_id)
                            .await;
                    }
                    Some(RoutePlan::Sequential(dispatch_plan)) => plan = Some(dispatch_plan),
                    None => {}
                }
            }
            // Not a fan-out: NOW dial this (sequential) attempt.
            self.dial(&mut attempt, forwarder).await;
            let Attempt { action, ctx, mut composition, steps, forward, deadline_at } = attempt;
            // Observation seam: record THIS (sequential) attempt's Actions into the shared log —
            // so a multi-attempt call's audit trace carries every attempt, not just the last.
            if let Some(o) = &self.observed {
                o.steps.lock().unwrap_or_else(|p| p.into_inner()).extend(steps);
            }
            let has_next = plan.as_ref().is_some_and(|p| attempt_idx < p.candidates.len());

            match action {
                // Built-in: a rejection. If THIS attempt set the `RedispatchOnReject` marker
                // (a FIDELITY reject — `translate`'s `RejectAndFallBack`: the target can't
                // express the call) and a fallback target remains, re-dispatch instead of
                // returning. A POLICY reject (authz `403`) sets no marker → returned as-is.
                ReactiveAction::Reject { status, reason } => {
                    if has_next && ctx.extensions.get::<RedispatchOnReject>().is_some() {
                        trace.push(attempt_record(&ctx, "redispatch-on-reject".to_string()));
                        attempt_idx += 1;
                        continue;
                    }
                    trace.push(attempt_record(&ctx, format!("rejected-status-{}", status.0)));
                    self.emit_dispatch_trace(&trace, plan.is_some());
                    signal_done(&done);
                    return Response::unary(status, reason.as_str().as_bytes().to_vec());
                }
                // Built-in: the kernel dialed the upstream. On a RETRYABLE failure (5xx/429 or a
                // deadline timeout) with a fallback target still to try — and BEFORE any byte
                // reaches the client — re-dispatch; otherwise tee + post-effect as usual.
                ReactiveAction::Forward { .. } => match forward {
                    Some(ForwardOutcome::Missing) | None => {
                        signal_done(&done);
                        return Response::unary(StatusCode(500), b"internal error: request missing at dispatch".to_vec());
                    }
                    // Deadline fired before headers → re-dispatchable transport failure.
                    Some(ForwardOutcome::TimedOut) => {
                        if has_next {
                            trace.push(attempt_record(&ctx, "retryable-timeout".to_string()));
                            attempt_idx += 1;
                            continue;
                        }
                        trace.push(attempt_record(&ctx, "timeout".to_string()));
                        self.emit_dispatch_trace(&trace, plan.is_some());
                        signal_done(&done);
                        return Response::unary(
                            StatusCode(504),
                            b"upstream timed out (gateway deadline exceeded)".to_vec(),
                        );
                    }
                    Some(ForwardOutcome::Answered(response)) => {
                        if has_next && is_retryable(response.status) {
                            trace.push(attempt_record(&ctx, format!("retryable-status-{}", response.status.0)));
                            attempt_idx += 1;
                            continue;
                        }
                        trace.push(attempt_record(&ctx, format!("delivered-status-{}", response.status.0)));
                        self.emit_dispatch_trace(&trace, plan.is_some());
                        return match composition.take() {
                            Some(composition) => {
                                self.deliver(response, ctx, composition, log, done, deadline_at).await
                            }
                            None => {
                                signal_done(&done);
                                response
                            }
                        };
                    }
                },
                // `Fulfill` serves a typed `UnifiedResponse` the chain produced — needs
                // outbound serialization (a later chapter); answer honestly (501).
                ReactiveAction::Fulfill { .. } => {
                    trace.push(attempt_record(&ctx, "fulfill-501".to_string()));
                    self.emit_dispatch_trace(&trace, plan.is_some());
                    signal_done(&done);
                    return Response::unary(
                        StatusCode(501),
                        b"Fulfill requires outbound wire-format serialization (not wired in Chapter 1)".to_vec(),
                    );
                }
                // Every other terminal is a Shortcut owned by an effector (the recorder's
                // `FetchRecording` replay, a cache hit, …). The served response flows through
                // the same delivery path (post-effect + transform).
                action => {
                    let mut served = None;
                    for effector in &self.effectors {
                        if let Some(response) = effector.fulfill(&action).await {
                            served = Some(response);
                            break;
                        }
                    }
                    trace.push(attempt_record(&ctx, "served-shortcut".to_string()));
                    self.emit_dispatch_trace(&trace, plan.is_some());
                    return match (served, composition.take()) {
                        (Some(response), Some(composition)) => {
                            self.deliver(response, ctx, composition, log, done, None).await
                        }
                        (Some(response), None) => {
                            signal_done(&done);
                            response
                        }
                        (None, _) => {
                            signal_done(&done);
                            Response::unary(
                                StatusCode(500),
                                format!("no effector for terminal action: {action:?}").into_bytes(),
                            )
                        }
                    };
                }
            }
        }
    }

    /// **The dispatch kernel — run ONE fully-governed attempt.** Re-run the whole pre-effect
    /// pipeline from the pristine request for a (possibly forced) target, then — if the terminal
    /// is `Forward` — dial the upstream, bounded by any `Deadline`. This is the SHARED primitive
    /// every dispatch strategy stands on: the sequential-fallback loop walks it, and the fan-out
    /// runs it concurrently per candidate. Because it goes through `evaluate_inner`, NO strategy
    /// ever makes a naked call — each attempt re-keys authz/credentials/translate/timeout on its
    /// own target. `forwarder` is the injected transport (one effect's tool, not the gateway's).
    async fn run_attempt(
        &self,
        pristine: Request,
        forced: Option<DispatchAttempt>,
        forwarder: &dyn Forwarder,
        call_id: CallId,
        attempt: u32,
    ) -> Attempt {
        let mut att = self.evaluate_attempt(pristine, forced, call_id, attempt).await;
        self.dial(&mut att, forwarder).await;
        att
    }

    /// The kernel's FIRST half: re-run the whole pre-effect pipeline for a (possibly forced)
    /// target — but do NOT dial yet (`forward` is `None`). `serve` evaluates the primary this way
    /// so it can read the dispatch plan and choose the execution shape (sequential vs fan-out)
    /// BEFORE any dial — so a fan-out doesn't dial the primary sequentially ahead of the race.
    async fn evaluate_attempt(
        &self,
        pristine: Request,
        forced: Option<DispatchAttempt>,
        call_id: CallId,
        attempt: u32,
    ) -> Attempt {
        let Evaluated { action, ctx, composition, steps, .. } =
            self.evaluate_inner(pristine, forced, call_id, attempt).await;
        Attempt { action, ctx, composition, steps, forward: None, deadline_at: None }
    }

    /// The kernel's SECOND half: if the attempt's terminal is `Forward`, dial the upstream (bounded
    /// by any `Deadline`) and record the outcome on the attempt. A no-op for non-`Forward` terminals.
    /// The deadline (from `timeout`) bounds the WHOLE call: the absolute instant stored here is
    /// reused by the delivery plane to bound the streaming body, not just time-to-headers.
    async fn dial(&self, attempt: &mut Attempt, forwarder: &dyn Forwarder) {
        let ReactiveAction::Forward { upstream } = &attempt.action else { return };
        let Some(request) = attempt.ctx.request.as_ref() else {
            attempt.forward = Some(ForwardOutcome::Missing);
            return;
        };
        let deadline_at =
            attempt.ctx.extensions.get::<Deadline>().map(|d| tokio::time::Instant::now() + d.0);
        let outcome = match deadline_at {
            Some(at) => match tokio::time::timeout_at(at, forwarder.forward(request, upstream)).await {
                Ok(resp) => ForwardOutcome::Answered(resp),
                Err(_elapsed) => ForwardOutcome::TimedOut,
            },
            None => ForwardOutcome::Answered(forwarder.forward(request, upstream).await),
        };
        attempt.deadline_at = deadline_at;
        attempt.forward = Some(outcome);
    }

    /// **Fan-out dispatch** — run every candidate CONCURRENTLY through the kernel, then reconcile.
    /// The parallel sibling of the sequential loop: each candidate is a fully-governed attempt
    /// (its own credentials/translation/timeout), so there are no naked calls. Every candidate is
    /// BILLED — post-effect runs for each — and a contributed `Selector` reconciles `CollectAll`
    /// into the winner, which is delivered through the normal path. Emits the `core.fanout-trace/v1`
    /// decision trace.
    /// Run the contributed `RoutingStrategy`s over a SCOPED `RoutingView` (the resolved primary +
    /// request/identity + a live-state seam) and return the FIRST `RoutePlan` produced — fallback
    /// chain or fan-out. `None` (no strategy had an opinion) → a plain single dispatch. This is the
    /// one place the kernel asks "where does this go?"; it reads no plan off the context, so live
    /// routing state never had to be parked on `ActionContext`.
    async fn decide_route(&self, ctx: &ActionContext) -> Option<RoutePlan> {
        let request = ctx.request.as_ref()?;
        // Empty live-state today; the type-map seam is ready for a health/cost/load capability to be
        // inserted (the provider-capacity chapter) without changing this call site (R11).
        let routing_state = RoutingState::default();
        let view = RoutingView {
            request,
            primary: ctx.upstream.as_ref(),
            model: ctx.model.as_ref(),
            identity: ctx.identity.as_ref(),
            state: &routing_state,
        };
        // PRECEDENCE CONTRACT (R6): strategies are consulted in a DETERMINISTIC order — the sorted
        // active-plugin order `build` collects them in, never registration/hash accident — and the
        // FIRST plan produced wins. Strategies are expected to be mutually exclusive by their `when`
        // conditions; if two nonetheless both produce a plan for one call, the later one is SHADOWED.
        // That used to be silent — now it's a loud warning naming the winner and the shadowed ones,
        // so an overlapping-rules misconfiguration is observable (a build-time refusal needs declared
        // static scopes — the routing-redesign step). The chosen plan is unchanged: first still wins.
        let mut chosen: Option<RoutePlan> = None;
        let mut winner = "";
        let mut shadowed: Vec<&str> = Vec::new();
        for strategy in &self.routing {
            if let Some(plan) = strategy.route(&view).await {
                if chosen.is_none() {
                    winner = strategy.name();
                    chosen = Some(plan);
                } else {
                    shadowed.push(strategy.name());
                }
            }
        }
        if !shadowed.is_empty() {
            eprintln!(
                "[routing] conflict: strategy '{winner}' wins; also matched (SHADOWED): {} — \
                 strategies should be mutually exclusive by their `when` conditions",
                shadowed.join(", ")
            );
        }
        chosen
    }

    async fn execute_fanout(
        &self,
        original: Request,
        targets: Vec<DispatchAttempt>,
        reconciliation: crate::core::runtime::context::Reconciliation,
        forwarder: &dyn Forwarder,
        call_id: CallId,
    ) -> Response {
        use crate::core::runtime::context::Reconciliation;
        // The observation sink (step log + done signal) is derived from `self.observed` — the same
        // pair `serve` builds for the sequential path; no need to thread it in.
        let log = self.observed.as_ref().map(|o| o.steps.clone());
        let done = self.observed.as_ref().map(|o| o.done.clone());
        let labels: Vec<String> = targets.iter().map(target_label).collect();
        // Run the candidates per the reconciliation. Both return per-target slots (`None` = a
        // cancelled/never-run candidate, billed as `unknown`) + the winner's global index. Every
        // candidate shares the logical `call_id`; its target position is its `attempt` index — so
        // each parallel attempt is individually accountable yet rolls up to one request.
        let (slots, winner_idx) = match reconciliation {
            Reconciliation::CollectAll => self.fanout_collect_all(&original, &targets, forwarder, &call_id).await,
            Reconciliation::FirstSuccess { cancel_losers } => {
                self.fanout_race(&original, &targets, cancel_losers, forwarder, &call_id).await
            }
        };
        self.finish_fanout(slots, winner_idx, labels, reconciliation, log, done).await
    }

    /// `CollectAll`: run EVERY candidate to completion concurrently, then a contributed `Selector`
    /// picks the winner among the successful ones. Returns all candidates (each `Some`).
    async fn fanout_collect_all(
        &self,
        original: &Request,
        targets: &[DispatchAttempt],
        forwarder: &dyn Forwarder,
        call_id: &CallId,
    ) -> (Vec<Option<CandidateCollected>>, Option<usize>) {
        let collected: Vec<CandidateCollected> = futures::future::join_all(
            targets.iter().enumerate().map(|(i, t)| {
                self.run_candidate_collected(original.clone(), t.clone(), forwarder, call_id.clone(), i as u32)
            }),
        )
        .await;
        let successful: Vec<usize> =
            (0..collected.len()).filter(|&i| collected[i].response.is_some()).collect();
        let winner = if successful.is_empty() {
            None
        } else {
            let answers: Vec<CollectedResponse> =
                successful.iter().map(|&i| collected[i].response.clone().unwrap()).collect();
            let ctx0 = &collected[successful[0]].ctx;
            let pick = match self.selectors.iter().find(|s| s.applies(ctx0)) {
                Some(sel) => sel.select(ctx0, &answers).await.min(answers.len() - 1),
                None => 0,
            };
            Some(successful[pick])
        };
        (collected.into_iter().map(Some).collect(), winner)
    }

    /// `FirstSuccess`: RACE the candidates; the first to complete with a 2xx wins. If
    /// `cancel_losers`, stop awaiting the rest (dropping their futures cancels them in-flight) —
    /// those candidates have UNKNOWN usage (the provider may have billed mid-flight), so they're
    /// recorded as `cancelled`, never billed-as-zero. Returns per-target slots (`None` = cancelled).
    async fn fanout_race(
        &self,
        original: &Request,
        targets: &[DispatchAttempt],
        cancel_losers: bool,
        forwarder: &dyn Forwarder,
        call_id: &CallId,
    ) -> (Vec<Option<CandidateCollected>>, Option<usize>) {
        use futures::stream::{FuturesUnordered, StreamExt};
        let mut slots: Vec<Option<CandidateCollected>> = (0..targets.len()).map(|_| None).collect();
        let mut winner: Option<usize> = None;
        let mut futs: FuturesUnordered<_> = targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let original = original.clone();
                let t = t.clone();
                let call_id = call_id.clone();
                async move { (i, self.run_candidate_collected(original, t, forwarder, call_id, i as u32).await) }
            })
            .collect();
        while let Some((i, c)) = futs.next().await {
            let ok = c.response.is_some();
            slots[i] = Some(c);
            if ok && winner.is_none() {
                winner = Some(i);
                if cancel_losers {
                    break; // dropping `futs` below cancels the still-pending losers
                }
            }
        }
        drop(futs);
        (slots, winner)
    }

    /// Shared fan-out tail: emit the `core.fanout-trace/v1` trace (every candidate's outcome —
    /// `completed` / `failed-status-NNN` / `cancelled`), BILL each completed candidate (post-effect
    /// runs per candidate; cancelled ones are NOT billed → honest), and deliver the winner through
    /// the normal delivery plane.
    async fn finish_fanout(
        &self,
        mut slots: Vec<Option<CandidateCollected>>,
        winner_idx: Option<usize>,
        labels: Vec<String>,
        reconciliation: crate::core::runtime::context::Reconciliation,
        log: Option<StepLog>,
        done: Option<std::sync::Arc<tokio::sync::Notify>>,
    ) -> Response {
        // Record every RUN candidate's pre-effect steps into the observe log.
        if let Some(o) = &self.observed {
            let mut guard = o.steps.lock().unwrap_or_else(|p| p.into_inner());
            for slot in slots.iter().flatten() {
                guard.extend(slot.steps.iter().cloned());
            }
        }
        let trace_candidates: Vec<FanOutCandidate> = (0..labels.len())
            .map(|i| FanOutCandidate {
                target: labels[i].clone(),
                outcome: match &slots[i] {
                    Some(c) if c.response.is_some() => "completed".to_string(),
                    Some(c) => c.failure.clone(),
                    None => "cancelled".to_string(),
                },
            })
            .collect();
        let Some(winner_idx) = winner_idx else {
            self.emit_fanout_trace(reconciliation, trace_candidates, None);
            signal_done(&done);
            return Response::unary(StatusCode(502), b"fan-out: no candidate produced a usable answer".to_vec());
        };
        self.emit_fanout_trace(reconciliation, trace_candidates, Some(labels[winner_idx].clone()));
        // Accounting: post-effect for each COMPLETED loser (each billed). DETACHED (R4) — a slow
        // loser sink must not delay the winner's first byte, so losers run off the response path
        // exactly like the normal `spawn_post_effect` delivery tail; cancelled candidates (`None`)
        // are not billed. Losers pass `done: None` so ONLY the winner's stream-EOF fires the
        // observe completion signal. The winner itself delivers via `deliver` (post-effect +
        // response-transform plane) below.
        let winner = slots[winner_idx].take().expect("winner slot present");
        for loser in slots.into_iter().flatten() {
            if let (Some(resp), Some(comp)) = (loser.response, loser.composition) {
                let mut ctx = loser.ctx;
                ctx.response = Some(resp);
                spawn_post_effect(self.composer.clone(), comp, ctx, log.clone(), None);
            }
        }
        let resp = winner.response.expect("winner has a response");
        let response =
            Response { status: resp.status, headers: resp.headers.clone(), body: BodyStream::from_chunks(resp.chunks) };
        match winner.composition {
            Some(comp) => self.deliver(response, winner.ctx, comp, log, done, None).await,
            None => {
                signal_done(&done);
                response
            }
        }
    }

    /// Run one fan-out candidate through the kernel and COLLECT its answer.
    async fn run_candidate_collected(
        &self,
        original: Request,
        target: DispatchAttempt,
        forwarder: &dyn Forwarder,
        call_id: CallId,
        attempt: u32,
    ) -> CandidateCollected {
        let att = self.run_attempt(original, Some(target), forwarder, call_id, attempt).await;
        self.collect_attempt(att).await
    }

    /// Collect an already-run [`Attempt`] into a fan-out candidate (fan-out must BUFFER answers to
    /// reconcile). A 2xx answer is a usable candidate; anything else is a labelled failure.
    async fn collect_attempt(&self, attempt: Attempt) -> CandidateCollected {
        let Attempt { action, ctx, composition, steps, forward, deadline_at } = attempt;
        let (response, failure) = match (&action, forward) {
            (ReactiveAction::Forward { .. }, Some(ForwardOutcome::Answered(r))) => {
                let Response { status, headers, body } = r;
                // Buffer the answer, bounded by the deadline. A deadline-hit OR a mid-stream error
                // makes this candidate a FAILURE — never a clean truncated answer the selector could
                // pick (the bug: a broken stream silently became a usable short response).
                let collected = match deadline_at {
                    Some(at) => tokio::time::timeout_at(at, body.collect_chunks()).await,
                    None => Ok(body.collect_chunks().await),
                };
                match collected {
                    Err(_) => (None, "timeout".to_string()),
                    Ok((_, true)) => (None, "stream-error".to_string()),
                    Ok((chunks, false)) if (200..300).contains(&status.0) => {
                        (Some(CollectedResponse { status, headers, chunks }), String::new())
                    }
                    Ok((_, false)) => (None, format!("failed-status-{}", status.0)),
                }
            }
            (ReactiveAction::Forward { .. }, Some(ForwardOutcome::TimedOut)) => (None, "timeout".to_string()),
            (ReactiveAction::Reject { status, .. }, _) => (None, format!("rejected-status-{}", status.0)),
            _ => (None, "no-answer".to_string()),
        };
        CandidateCollected { ctx, composition, steps, response, failure }
    }

    /// Record the `core.fanout-trace/v1` decision trace on the observe seam (when observing).
    fn emit_fanout_trace(
        &self,
        reconciliation: crate::core::runtime::context::Reconciliation,
        candidates: Vec<FanOutCandidate>,
        selected: Option<String>,
    ) {
        let Some(o) = &self.observed else { return };
        let action = Action::gateway(ActionKind::Context(ContextUpdate::Extension(std::sync::Arc::new(FanOutTrace {
                reconciliation,
                candidates,
                selected,
            }))), "dispatch");
        o.steps.lock().unwrap_or_else(|p| p.into_inner()).push(action);
    }

    /// Observe a served call: record its Actions into `steps`, and fire `done` once the
    /// **asynchronous** post-effect pass completes. A caller (a test) drains the response
    /// body, awaits `done`, then reads `steps` — the way to read post-effect results now
    /// that they run off the response path. Set before the gateway is wrapped/served;
    /// single-request semantics (the log accumulates across calls, like `dialed()`). This
    /// is the seam a real `audit` plugin would formalize (roadmap: audit emission).
    /// Record the per-attempt dispatch trace onto the observe seam (when observing) — a
    /// `core.dispatch-trace/v1` Extension in the step log, read back like any plugin value. The
    /// engine's own audit record of WHAT it decided across (possibly re-dispatched) attempts;
    /// production leaves the observer unset, so this is a no-op on the fast path.
    fn emit_dispatch_trace(&self, attempts: &[AttemptRecord], enabled: bool) {
        // Only a dispatch SEQUENCE (a call with a fallback `DispatchPlan`) records a trace — a
        // plain single-attempt call emits nothing, so it never shows up as a spurious Extension
        // in post-effect timing assertions.
        if !enabled {
            return;
        }
        let Some(o) = &self.observed else { return };
        let action = Action::gateway(ActionKind::Context(ContextUpdate::Extension(std::sync::Arc::new(DispatchTrace {
                attempts: attempts.to_vec(),
            }))), "dispatch");
        o.steps.lock().unwrap_or_else(|p| p.into_inner()).push(action);
    }

    pub fn observe(&mut self, steps: StepLog, done: std::sync::Arc<tokio::sync::Notify>) {
        self.observed = Some(Observed { steps, done });
    }

    /// Deliver a response (from a live dial OR a shortcut replay) through the right path: if any
    /// plugin-contributed `ResponseTransformer` applies, BUFFER and run the transform plane
    /// (translation re-serializing into the client's format); otherwise stream it through
    /// verbatim with the post-effect tee. `serve` only asks "does it apply" and "run it" — it
    /// holds no wire knowledge. The single delivery seam both terminal arms share, so a cassette
    /// HIT and a fresh answer are transformed identically.
    async fn deliver(
        &self,
        response: Response,
        ctx: ActionContext,
        composition: Arc<Composition>,
        log: Option<StepLog>,
        done: Option<std::sync::Arc<tokio::sync::Notify>>,
        deadline_at: Option<tokio::time::Instant>,
    ) -> Response {
        let applicable: Vec<_> =
            self.transformers.iter().filter(|t| t.applies(&ctx)).cloned().collect();
        if applicable.is_empty() {
            self.stream_with_post_effect(response, ctx, composition, log, done, deadline_at)
        } else {
            self.transform_and_serve(response, ctx, composition, applicable, deadline_at).await
        }
    }

    /// Tee the response stream ONCE: each chunk flows to the client first-byte-fast
    /// while a copy accumulates; at end-of-stream the collected answer is set on `ctx`
    /// and the generic POST-effect pass runs (`usage`, `recorder`, audit, …).
    /// This is the single, plugin-agnostic mechanism the constraint demands — `serve`
    /// names nothing; whatever the composition put at `ResponseStream`/`AuditEmit` runs.
    /// Post-effect therefore fires only on a FULLY-consumed response (honest: usage is
    /// recorded for completed calls; a mid-stream disconnect records nothing).
    fn stream_with_post_effect(
        &self,
        response: Response,
        ctx: ActionContext,
        composition: Arc<Composition>,
        log: Option<StepLog>,
        done: Option<std::sync::Arc<tokio::sync::Notify>>,
        deadline_at: Option<tokio::time::Instant>,
    ) -> Response {
        let composer = self.composer.clone();
        let Response { status, headers, body } = response;
        let resp_headers = headers.clone();
        // Move everything the EOF closure needs by value — it must be `'static`, so it
        // can't borrow `self`. (Same shape the recorder's tee used before it migrated
        // onto this plane.)
        let post = Some((ctx, composition, composer, status, headers, log, done));
        let tee = futures::stream::unfold(
            (body, Vec::<Vec<u8>>::new(), post),
            move |(mut inner, mut buf, mut post)| async move {
                // Bound each chunk poll by the WHOLE-CALL deadline (set at the effect): a
                // body that stalls past it is cut off mid-stream, not just slow-headers.
                let polled = match deadline_at {
                    Some(at) => tokio::time::timeout_at(at, inner.next()).await,
                    None => Ok(inner.next().await),
                };
                let chunk = match polled {
                    Ok(c) => c,
                    Err(_elapsed) => {
                        // Deadline fired mid-stream → break the body (the client sees a
                        // truncated stream), suppress post-effect, release any observer.
                        if let Some((.., done)) = post.take() {
                            signal_done(&done);
                        }
                        return Some((
                            Err(std::io::Error::other("gateway deadline exceeded mid-stream")),
                            (inner, buf, None),
                        ));
                    }
                };
                match chunk {
                    Some(Ok(chunk)) => {
                        buf.push(chunk.clone());
                        Some((Ok(chunk), (inner, buf, post)))
                    }
                    // Upstream errored mid-stream: propagate the error to the client (the
                    // body breaks) and DROP `post` so the EOF branch never runs — a
                    // truncated stream is not a completed call, so usage / recording must
                    // not treat it as one. But an observer awaiting completion must still be
                    // RELEASED — fire `done` before dropping, or it hangs.
                    Some(Err(e)) => {
                        if let Some((.., done)) = post.take() {
                            signal_done(&done);
                        }
                        Some((Err(e), (inner, buf, None)))
                    }
                    None => {
                        if let Some((mut ctx, composition, composer, status, headers, log, done)) = post.take() {
                            ctx.response = Some(CollectedResponse {
                                status,
                                headers,
                                chunks: std::mem::take(&mut buf),
                            });
                            spawn_post_effect(composer, composition, ctx, log, done);
                        }
                        None
                    }
                }
            },
        );
        Response { status, headers: resp_headers, body: BodyStream::from_try_stream(tee) }
    }

    /// **Response-transform path** (buffers — a transform can't stream yet). When a plugin
    /// contributed a `ResponseTransformer` that `applies` to this call, `serve` buffers the
    /// upstream answer and runs the transform plane to produce the delivery bytes (e.g.
    /// translation re-serializing the provider's answer into the client's wire format). The
    /// RAW upstream answer is what post-effect observes (usage reads the *provider's* real
    /// bytes), NOT the transformed delivery. `serve` names no plugin: it just runs whatever
    /// transformers the composition contributed, in order.
    /// TODO(streaming-transform): transform SSE events on the fly instead of buffering.
    async fn transform_and_serve(
        &self,
        response: Response,
        mut ctx: ActionContext,
        composition: Arc<Composition>,
        transformers: Vec<Arc<dyn crate::core::runtime::effector::ResponseTransformer>>,
        deadline_at: Option<tokio::time::Instant>,
    ) -> Response {
        // The observe sink (step log + done signal), derived from `self.observed` — the same pair
        // `serve` builds; no need to thread it in.
        let log = self.observed.as_ref().map(|o| o.steps.clone());
        let done = self.observed.as_ref().map(|o| o.done.clone());
        let Response { status, headers, body } = response;
        // Buffer the answer, bounded by the deadline. A deadline-hit → 504; a mid-stream error →
        // 502 — never a clean, short body the client would mistake for a complete answer.
        let (chunks, errored) = match deadline_at {
            Some(at) => match tokio::time::timeout_at(at, body.collect_chunks()).await {
                Ok(c) => c,
                Err(_) => {
                    signal_done(&done);
                    return Response::unary(StatusCode(504), b"upstream timed out (gateway deadline exceeded)".to_vec());
                }
            },
            None => body.collect_chunks().await,
        };
        if errored {
            signal_done(&done);
            return Response::unary(StatusCode(502), b"upstream stream error during buffered transform".to_vec());
        }
        let raw = CollectedResponse { status, headers: headers.clone(), chunks };
        // THREE views of one answer (R2), so each consumer gets the right one:
        //   • DELIVERED — every applicable transformer, in composition order: what the CLIENT gets
        //     (e.g. translate re-serializes to the client's wire format, then sanitize redacts it).
        //   • SAFE (post-effect/observability) — only the *redacting, format-PRESERVING* transformers
        //     (`post_effect_sees_delivered() == true`, e.g. sanitize) folded over RAW. PII is removed
        //     but the PROVIDER wire-format is kept, so the usage/unified parsers can still read it.
        //   • RAW — the untouched upstream bytes (only used when no transformer applies).
        // The SAFE view is the fix for the translate+sanitize leak: the post-effect plane used to
        // fall back to RAW whenever a format-changing transform was present, so sanitize's redaction
        // was bypassed and PII reached usage/otel/audit. Now redaction always reaches export.
        let mut delivered = raw.clone();
        let mut safe = raw.clone();
        let mut traces: Vec<std::sync::Arc<dyn crate::core::runtime::context::ContextValue>> = Vec::new();
        let mut applied_any = false;
        for t in &transformers {
            if t.applies(&ctx) {
                applied_any = true;
                // SAFE view: redacting/format-preserving transformers also fold over RAW (provider
                // format), so the post-effect parsers see redacted-but-parseable bytes.
                if t.post_effect_sees_delivered() {
                    let (redacted, _) = t.transform(&ctx, safe).await;
                    safe = redacted;
                }
                // DELIVERED view: the full client-facing chain.
                let (rewritten, trace) = t.transform(&ctx, delivered).await;
                delivered = rewritten;
                if let Some(tr) = trace {
                    traces.push(tr);
                }
            }
        }
        // Record any transform TRACES on the observe seam (e.g. `sanitize.trace/v1`) — what the
        // delivery-side transform did, auditable alongside the post-effect plugin values.
        if let Some(o) = &self.observed {
            let mut guard = o.steps.lock().unwrap_or_else(|p| p.into_inner());
            for tr in traces {
                guard.push(Action::gateway(ActionKind::Context(ContextUpdate::Extension(tr)), "transform"));
            }
        }
        // Post-effect observes the SAFE view (redacted, provider-format) when anything transformed;
        // the untouched RAW only when nothing applied.
        ctx.response = Some(if applied_any { safe } else { raw });
        spawn_post_effect(self.composer.clone(), composition, ctx, log, done);
        let CollectedResponse { status, headers, chunks } = delivered;
        Response { status, headers, body: BodyStream::from_chunks(chunks) }
    }
}

/// Spawn the post-effect pass as a **detached background callback** — the client already
/// has the answer, so usage/recording/pricing/audit run off the response path. Performs the
/// effects; when observing, records each Action into `log` (one run, read back later) and
/// fires `done` so a test can await it. A post-effect error is the honest floor — logged,
/// never panics. Shared by the streaming tee (at EOF) and the translated-response path.
/// TODO(graceful-drain): a detached task can be dropped on shutdown/reload (losing a usage
/// row / recording) — production must track these and await them on drain.
fn spawn_post_effect(
    composer: Composer,
    composition: Arc<Composition>,
    mut ctx: ActionContext,
    log: Option<StepLog>,
    done: Option<std::sync::Arc<tokio::sync::Notify>>,
) {
    tokio::spawn(async move {
        let executor = match log {
            Some(log) => LiveExecutor::recording(log),
            None => LiveExecutor::new(),
        };
        if let Err(e) = Pipeline::new(composer).run_post_effect(&composition, &mut ctx, &executor).await {
            eprintln!("[post-effect] pipeline error: {e}");
        }
        signal_done(&done);
    });
}

/// Fire the observation completion signal, if a test is observing. A no-op in production
/// (no observer). Called on every `serve` exit — the post-effect arms from the background
/// task when post-effect finishes, the others inline (nothing to wait for) — so an observer
/// awaiting it never hangs.
fn signal_done(done: &Option<std::sync::Arc<tokio::sync::Notify>>) {
    if let Some(d) = done {
        d.notify_one();
    }
}

/// Is an upstream response status RETRYABLE — i.e. should a fallback target be tried? Generic
/// HTTP semantics (server errors + rate-limit), the dispatcher's call; WHICH targets to try is
/// the `fallback` plugin's policy (the `DispatchPlan`). `429` and `5xx` only — a `4xx` like
/// `400`/`403` is the caller's fault and re-dispatching wouldn't help.
fn is_retryable(status: StatusCode) -> bool {
    status.0 == 429 || (500..600).contains(&status.0)
}

/// One fully-governed dispatch attempt: the pre-effect evaluation (terminal `action` + `ctx` +
/// `composition` + decision `steps`) plus the dial outcome (`forward`, set iff the terminal was
/// `Forward`). The unit the [`Gateway::run_attempt`] kernel produces and every dispatch strategy
/// consumes.
struct Attempt {
    action: ReactiveAction,
    ctx: ActionContext,
    composition: Option<Arc<Composition>>,
    steps: Vec<Action>,
    forward: Option<ForwardOutcome>,
    /// The absolute deadline instant the dial was bounded by (if any) — reused by the delivery
    /// plane to bound the streaming body too.
    deadline_at: Option<tokio::time::Instant>,
}

/// One fan-out candidate's COLLECTED result: its context + composition (for per-candidate
/// post-effect billing) + the buffered answer (`Some` iff it completed 2xx) or a failure label.
struct CandidateCollected {
    ctx: ActionContext,
    composition: Option<Arc<Composition>>,
    steps: Vec<Action>,
    response: Option<CollectedResponse>,
    failure: String,
}

/// `anthropic/claude-opus-4-8` (or just `anthropic`) — the human-readable target of a candidate.
fn target_label(t: &DispatchAttempt) -> String {
    match &t.model {
        Some(m) => format!("{}/{}", t.upstream.provider.0, m.0),
        None => t.upstream.provider.0.clone(),
    }
}

/// What dialing the upstream produced for a `Forward` attempt.
enum ForwardOutcome {
    /// The upstream answered (streaming response; status known up front).
    Answered(Response),
    /// The deadline fired before headers — a transport-class, re-dispatchable failure.
    TimedOut,
    /// The request was absent at dispatch — an internal 500 (should never happen in flight).
    Missing,
}

/// Snapshot one attempt's decision into an [`AttemptRecord`]: the semantic target
/// (`provider`/`model`) the chain resolved + the concrete upstream (`host`/`path`) it would
/// dial, tagged with `outcome`. Empty fields if no upstream resolved (a pre-resolve reject).
fn attempt_record(ctx: &ActionContext, outcome: String) -> AttemptRecord {
    match &ctx.upstream {
        Some(u) => AttemptRecord {
            attempt: ctx.attempt,
            provider: u.provider.clone(),
            model: ctx.model.clone(),
            host: u.host.clone(),
            path: u.path.clone(),
            outcome,
        },
        // No upstream resolved (a pre-resolve reject) — empty target newtypes.
        None => AttemptRecord {
            attempt: ctx.attempt,
            provider: crate::domain::targets::ProviderId(String::new()),
            model: None,
            host: crate::domain::names::Hostname::new(""),
            path: crate::domain::names::RoutePath::new(""),
            outcome,
        },
    }
}

/// The shared PRE-effect result: the terminal Action + decision trace, plus the
/// LIVE `ctx` (request still inside) and the frozen composition `serve` reuses for the
/// post-effect pass. `evaluate` projects this to a `Decision` and drops the rest;
/// `serve` keeps it.
struct Evaluated {
    action: ReactiveAction,
    chain: Vec<MiddlewareName>,
    steps: Vec<Action>,
    annotations: Annotations,
    ctx: ActionContext,
    composition: Option<Arc<Composition>>,
}

impl Evaluated {
    /// An early rejection (404 no route / 500 chain error) — no composition, the
    /// request stays in `ctx` so the decision view can hand it back.
    fn rejected(ctx: ActionContext, status: StatusCode, reason: impl Into<String>) -> Self {
        Self {
            action: ReactiveAction::Reject { status, reason: Reason::new(reason.into()) },
            chain: Vec::new(),
            steps: Vec::new(),
            annotations: Annotations::new(),
            ctx,
            composition: None,
        }
    }

    /// **Catch-all proxy mode** (`catch_all` config): no provider owns this route, so forward the
    /// request verbatim to the configured `host` (the original path, byte-for-byte). `composition:
    /// None` means `serve` dials and returns the answer with NO post-effect chain — a plain,
    /// ungoverned reverse proxy. The terminal is a `Forward` to a synthetic `proxy` upstream.
    fn catch_all_forward(ctx: ActionContext, host: crate::domain::names::Hostname, route: crate::domain::names::RoutePath) -> Self {
        let upstream = crate::domain::targets::Upstream {
            provider: crate::domain::targets::ProviderId("proxy".to_string()),
            host,
            path: route,
            wire_format: None,
            traffic_kind: crate::domain::targets::TrafficKind::LlmCall,
        };
        Self {
            action: ReactiveAction::Forward { upstream },
            chain: vec![MiddlewareName::new("proxy")],
            steps: Vec::new(),
            annotations: Annotations::new(),
            ctx,
            composition: None,
        }
    }
}

/// A terminal Action ends the chain (vs `RewriteCall`/`Continue`, which don't).
fn is_terminal(action: &ReactiveAction) -> bool {
    matches!(
        action,
        ReactiveAction::Forward { .. }
            | ReactiveAction::Reject { .. }
            | ReactiveAction::Fulfill { .. }
            | ReactiveAction::FetchRecording { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::{Gateway, PluginInstanceId};
    use crate::config::manager::ConfigSnapshot;
    use crate::domain::names::MiddlewareName;
    use std::collections::BTreeMap;

    fn cfg(toml: &str) -> ConfigSnapshot {
        toml::from_str(toml).expect("valid config")
    }

    /// Hot reload is GRANULAR: a config change re-instantiates ONLY the plugins
    /// whose config changed; the rest are reused as-is (state and all). Proven via
    /// `plugin_instances` — a reused plugin keeps its instance identity, a rebuilt
    /// one gets a new one. (This is the one reload behavior we test in Rust, not a
    /// scenario.) No `Persistent` side-bag: a plugin's state survives because its
    /// *instance* survives.
    #[test]
    fn reload_rebuilds_only_what_changed() {
        let id = |g: &BTreeMap<MiddlewareName, PluginInstanceId>, name: &str| {
            *g.get(&MiddlewareName::new(name)).unwrap_or_else(|| panic!("no plugin {name}"))
        };

        // Floor (resolve + relay) + recorder, in-memory backend.
        let gen0 = Gateway::from_config(&cfg("[providers.anthropic]\n[plugins.recorder]\n")).unwrap();
        let g0 = gen0.plugin_instances();

        // Change ONLY the recorder's config; providers untouched.
        let gen1 = gen0
            .reload(&cfg("[providers.anthropic]\n[plugins.recorder.backend]\nkind = \"memory\"\n"))
            .unwrap();
        let g1 = gen1.plugin_instances();
        assert_eq!(id(&g0, "resolve"), id(&g1, "resolve"), "providers unchanged → resolve reused");
        assert_eq!(id(&g0, "relay"), id(&g1, "relay"), "relay reads no config → never rebuilt");
        assert_ne!(id(&g0, "recorder"), id(&g1, "recorder"), "recorder config changed → rebuilt");

        // Change ONLY providers (add openai); the recorder block is identical.
        let gen2 = gen1
            .reload(&cfg(
                "[providers.anthropic]\n[providers.openai]\n[plugins.recorder.backend]\nkind = \"memory\"\n",
            ))
            .unwrap();
        let g2 = gen2.plugin_instances();
        assert_ne!(id(&g1, "resolve"), id(&g2, "resolve"), "providers changed → resolve rebuilt");
        assert_eq!(id(&g1, "recorder"), id(&g2, "recorder"), "recorder config unchanged → reused");
        assert_eq!(id(&g1, "relay"), id(&g2, "relay"), "relay still reused");
    }

    /// Hot reload re-hosts LIVE: the same request, after a `base_url` swap, resolves
    /// to the new upstream — no restart. The behavioral half of reload (granularity
    /// is above). It's a Rust unit test, not a scenario: reload is inherently
    /// multi-state (build → reload → observe), which the single-request grid can't model.
    #[tokio::test]
    async fn reload_moves_the_upstream() {
        use crate::core::runtime::action::ReactiveAction;
        use crate::domain::names::RoutePath;
        use crate::domain::request::{Method, Request};

        let req = || Request {
            method: Method::Post,
            path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
            query: None,
            headers: Default::default(),
            body: Default::default(),
        };
        fn forward_host(d: super::Decision) -> String {
            match d.action {
                ReactiveAction::Forward { upstream } => upstream.host.as_str().to_string(),
                other => panic!("expected Forward, got {other:?}"),
            }
        }

        let gw = Gateway::from_config(&cfg("[providers.anthropic]\n")).unwrap();
        assert_eq!(forward_host(gw.evaluate(req()).await), "api.anthropic.com");

        let gw = gw.reload(&cfg("[providers.anthropic]\nbase_url = \"my-proxy.internal\"\n")).unwrap();
        assert_eq!(forward_host(gw.evaluate(req()).await), "my-proxy.internal", "live re-host moved the upstream");
    }
}
