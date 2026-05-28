//! Pipeline — the Behavior runtime.
//!
//! Per behavior.md: *"A Pipeline of Middlewares runs per call. Each Middleware,
//! at its Stage, reads Information Sources, evaluates Policies, and produces
//! Actions."* That's the entire mechanism.

pub mod action;
pub mod composer;
pub mod context;
pub mod executor;
pub mod layer;
pub mod middleware;
pub mod pipeline;
pub mod policy;
pub mod route_table;
pub mod services;
pub mod stage;

#[cfg(test)]
pub mod test_fixtures;
