//! Shared cross-cutting types for nanogateway.
//!
//! This crate is intentionally tiny: it exists so `nanogateway-config`,
//! `nanogateway-rate-limiting`, and the `nanogateway` binary can all agree on
//! types like [`Target`] and [`Resource`] without one of them depending on
//! another. Keeping the dependency graph one-way (everything depends on this
//! crate; this crate depends on nothing) is what lets new variants land
//! without crate-ordering rewrites.

mod resource;
mod target;

pub use resource::Resource;
pub use target::Target;
