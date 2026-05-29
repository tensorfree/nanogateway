//! Chapter 1 — the passthrough reverse-proxy **Gateway**.
//!
//! A `Gateway` is built **from config** and is the *subject* a scenario runs
//! against. It produces exactly one reactive `Action` per request:
//!
//!   * `Reject(404)` — no Provider serves this path (no provider, no route);
//!   * `Reject(401)` — the request carries no key, so there's nothing to forward;
//!   * `Forward(upstream)` — a valid request → relay to the provider's host.
//!
//! `decide` is the decision (inside/logical view); `serve` executes it through a
//! `Forwarder` (outside/real view). Hot reload = building a *new* `Gateway` from
//! a *new* config — e.g. one whose provider sets a `base_url` override (F30), so
//! the forward target moves. Later chapters fold this into the pipeline.

use crate::config::provider::ConfigSnapshot;
use crate::domain::names::{Reason, RoutePath, StatusCode};
use crate::domain::provider::Provider;
use crate::domain::request::Request;
use crate::domain::targets::Upstream;
use crate::core::transport::forward::{Body, Forwarder, Response};
use crate::core::runtime::action::ReactiveAction;
use crate::providers::{registry, ProviderKey, ProviderMount};

/// The Chapter-1 gateway: the providers it serves. Built from config; rebuilt
/// from a new config on hot reload. Each provider is already fully configured
/// (the registry factory applied any `base_url` override, F30), so the gateway
/// holds no override bookkeeping of its own.
pub struct Gateway {
    providers: Vec<Box<dyn Provider>>,
}

impl Gateway {
    /// Convenience: a gateway exposing these providers as default instances
    /// (no overrides). Sugar over `from_config`.
    pub fn with_providers(keys: &[&str]) -> Self {
        let providers = keys
            .iter()
            .map(|k| (ProviderKey(k.to_string()), ProviderMount::default()))
            .collect();
        Self::from_config(&ConfigSnapshot { providers, ..Default::default() })
    }

    /// Build a gateway from a config snapshot — the constructor that "receives
    /// config." Hot reload calls this again with the next snapshot. The registry
    /// factory ([`ProviderRegistry::build_mount`]) builds each provider fully
    /// configured (override applied), so this is just a map.
    pub fn from_config(cfg: &ConfigSnapshot) -> Self {
        let reg = registry();
        let providers = cfg
            .providers
            .iter()
            .map(|(key, mount)| reg.build_mount(key, mount).expect("known provider"))
            .collect();
        Self { providers }
    }

    /// The decision for a request — no execution (inside/logical view).
    pub fn decide(&self, req: &Request) -> ReactiveAction {
        // 1. Route resolution. No provider serves this path → Reject(404).
        let Some(provider) = self
            .providers
            .iter()
            .find(|p| p.routes().iter().any(|r| r.path == req.path))
        else {
            return ReactiveAction::Reject {
                status: StatusCode(404),
                reason: Reason::new(format!("no provider serves {}", req.path)),
            };
        };

        // 2. Forwardable? A passthrough relays the caller's OWN credential; no
        //    key → nothing to forward → Reject(401).
        if !req.headers.has_api_key() {
            return ReactiveAction::Reject {
                status: StatusCode(401),
                reason: Reason::new("missing API key"),
            };
        }

        // 3. Forward to the upstream: the provider's host (the registry factory
        //    already applied any base_url override, F30) + the SDK path (request
        //    path minus the `/v1/proxy/{provider}` prefix).
        ReactiveAction::Forward {
            upstream: Upstream {
                provider: provider.id().clone(),
                host: provider.hostname().clone(),
                path: strip_proxy_prefix(&req.path, provider.id().0.as_str()),
            },
        }
    }

    /// Execute: decide, then relay a `Forward` via the `Forwarder` (outside/real
    /// view — pass a `RecordingForwarder` to test without a network).
    pub async fn serve(&self, req: &Request, forwarder: &dyn Forwarder) -> Response {
        match self.decide(req) {
            ReactiveAction::Reject { status, reason } => Response { status, body: Body::text(reason.as_str()) },
            ReactiveAction::Forward { upstream } => forwarder.forward(req, &upstream).await,
            other => Response {
                status: StatusCode(500),
                body: Body::text(format!("chapter 1 produces only Reject/Forward, got {other:?}")),
            },
        }
    }
}

/// `/v1/proxy/anthropic/v1/messages` + provider `anthropic` → `/v1/messages`.
fn strip_proxy_prefix(path: &RoutePath, provider: &str) -> RoutePath {
    let prefix = format!("/v1/proxy/{provider}");
    RoutePath::new(path.as_str().strip_prefix(&prefix).unwrap_or(path.as_str()))
}
