//! # core — the plugin-architecture framework. **THIS FOLDER NEVER CHANGES.**
//!
//! ```text
//!   ┌───────────────────────────────────────────────────────────────────┐
//!   │  FROZEN.  Adding a plugin or a provider must NOT touch this folder.  │
//!   │  If a feature forces an edit here, the design is wrong — that is     │
//!   │  the whole bet (foundation-vs-feature).  See ../../CORE.md.          │
//!   └───────────────────────────────────────────────────────────────────┘
//! ```
//!
//! Everything a plugin plugs *into* lives here, and nothing a plugin *is*.
//! Organized into frozen concerns:
//!
//!   * [`runtime`] — the Behavior runtime: the pipeline engine (`composer`,
//!     `executor`, `pipeline`, `context`, `services`) + the plugin contract
//!     (`layer`, `middleware`, `action`, `stage`) a plugin implements.
//!   * [`transport`] — the wire IO: the `Forwarder` seam + the real
//!     `HttpForwarder`, and (soon) the inbound axum server.
//!
//! The test of the boundary (FINDING F15): grep this folder for any plugin or
//! provider name — `rate-limit`, `recorder`, `anthropic` — and find nothing.
//! `tests/core_is_frozen.rs` enforces exactly that.

pub mod runtime;
pub mod transport;
