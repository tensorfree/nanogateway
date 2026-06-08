//! runtime — the Behavior runtime: the pipeline engine + the plugin contract.
//!
//! Per behavior.md: *"A Pipeline of Middlewares runs per call. Each Middleware,
//! at its Stage, reads Information Sources, evaluates Policies, and produces
//! Actions."* That's the entire mechanism — and the contract a plugin implements
//! (`capability`, `middleware`, `action`, `stage`) without ever editing it.

pub mod action;
pub mod admission;
pub mod capability;
pub mod composer;
pub mod context;
pub mod effector;
pub mod executor;
pub mod middleware;
pub mod pipeline;
pub mod policy;
pub mod route_table;
pub mod routing;
pub mod services;
pub mod stage;

#[cfg(test)]
pub mod test_fixtures;
