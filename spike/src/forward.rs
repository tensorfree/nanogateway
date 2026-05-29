//! Forwarding — *executing* a `Forward` decision against an upstream.
//!
//! Chapter 1 has two test layers:
//!   * **inside / logical** — `passthrough::decide` returns the *Action* (the
//!     decision); you assert it with no client and no socket (the scenario
//!     harness). Action production is separate from execution.
//!   * **outside / real** — something must *perform* the `Forward`: relay the
//!     request to the upstream and return its response. That something is a
//!     [`Forwarder`], and it is **a trait on purpose**. *How* it relays —
//!     connection pools, TLS, reqwest/hyper, retries, timeouts — is the impl's
//!     business and WILL change; the gateway depends only on this seam.
//!
//! Production ships an `HttpForwarder` (not in the spike — it'd pull in a real
//! client). Tests use [`RecordingForwarder`] — the Go `httptest.NewRecorder`
//! analog: it records what was dialed and returns a canned response.

use std::sync::Mutex;

use async_trait::async_trait;

use crate::domain::names::StatusCode;
use crate::domain::request::Request;
use crate::domain::targets::Upstream;

/// Opaque response bytes — we never parse them in a passthrough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body(pub Vec<u8>);

impl Body {
    pub fn text(s: impl AsRef<str>) -> Self {
        Body(s.as_ref().as_bytes().to_vec())
    }
    pub fn as_str(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }
}

/// What the gateway returns to the client.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: StatusCode,
    pub body: Body,
}

/// The relay seam. The gateway hands a `Forwarder` the request + resolved
/// upstream; the impl performs the actual transport and returns the response.
#[async_trait]
pub trait Forwarder: Send + Sync {
    async fn forward(&self, req: &Request, upstream: &Upstream) -> Response;
}

/// Test double — records every upstream it
/// was asked to dial and returns a fixed canned response. No network.
pub struct RecordingForwarder {
    canned: Response,
    dialed: Mutex<Vec<Upstream>>,
}

impl RecordingForwarder {
    /// A recorder whose fake upstream always returns this status + body.
    pub fn returning(status: StatusCode, body: impl AsRef<str>) -> Self {
        Self {
            canned: Response { status, body: Body::text(body) },
            dialed: Mutex::new(Vec::new()),
        }
    }

    /// Everything the gateway asked to relay (in order). Empty means the request
    /// was rejected before any upstream was dialed.
    pub fn dialed(&self) -> Vec<Upstream> {
        self.dialed.lock().unwrap().clone()
    }
}

#[async_trait]
impl Forwarder for RecordingForwarder {
    async fn forward(&self, _req: &Request, upstream: &Upstream) -> Response {
        self.dialed.lock().unwrap().push(upstream.clone());
        self.canned.clone()
    }
}
