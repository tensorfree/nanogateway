//! Chapter 1 — the passthrough reverse proxy's decision.
//!
//! `decide` IS the whole Chapter-1 gateway: given the inbound `Request` and the
//! configured Providers, it produces exactly one reactive `Action`:
//!
//!   * `Reject(404)` — no Provider serves this path (no provider, no route);
//!   * `Reject(401)` — the request carries no key, so there's nothing to forward;
//!   * `Forward(upstream)` — a valid request → relay to the provider's host.
//!
//! It reads only the request's transport facts (path, headers) — never the body.
//! Later chapters fold this into the middleware pipeline; here it's a pure
//! function, so you test the *decision* with no server and no upstream.

use crate::domain::names::{Reason, RoutePath, StatusCode};
use crate::domain::provider::Provider;
use crate::domain::request::Request;
use crate::domain::targets::Upstream;
use crate::pipeline::action::ReactiveAction;

pub fn decide(req: &Request, providers: &[Box<dyn Provider>]) -> ReactiveAction {
    // 1. Route resolution. Does any configured Provider mount this exact path?
    //    No provider, no route → Reject(404).
    let Some(provider) = providers
        .iter()
        .find(|p| p.routes().iter().any(|r| r.path == req.path))
    else {
        return ReactiveAction::Reject {
            status: StatusCode(404),
            reason: Reason::new(format!("no provider serves {}", req.path)),
        };
    };

    // 2. Forwardable? A passthrough relays the caller's OWN credential; with no
    //    key there is nothing to forward → Reject(401).
    if !req.headers.has_api_key() {
        return ReactiveAction::Reject {
            status: StatusCode(401),
            reason: Reason::new("missing API key"),
        };
    }

    // 3. Forward to the upstream: the provider's host + the SDK-native path (the
    //    request path with the `/v1/proxy/{provider}` prefix stripped).
    ReactiveAction::Forward {
        upstream: Upstream {
            provider: provider.id().clone(),
            host: provider.hostname().clone(),
            path: strip_proxy_prefix(&req.path, provider.id().0.as_str()),
        },
    }
}

/// `/v1/proxy/anthropic/v1/messages` + provider `anthropic` → `/v1/messages`.
fn strip_proxy_prefix(path: &RoutePath, provider: &str) -> RoutePath {
    let prefix = format!("/v1/proxy/{provider}");
    RoutePath::new(path.as_str().strip_prefix(&prefix).unwrap_or(path.as_str()))
}
