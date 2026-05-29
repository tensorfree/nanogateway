//! transport — the wire IO seam. FROZEN, like all of `core`.
//!
//! `forward` holds the `Forwarder` seam + the real `HttpForwarder` (the live
//! HTTPS client that relays a `Forward` to the upstream). The inbound HTTP
//! server (axum) lands here too — the plumbing the gateway runs on, never a
//! plugin.

pub mod forward;
