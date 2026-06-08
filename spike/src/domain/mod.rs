//! TrafficKind — the five bounded contexts.
//!
//! Per properties.md → "Bounded contexts match the doc structure": each of the
//! v3 concept domains is its own module. Cross-context references are explicit
//! and few; the Pipeline (in `pipeline/`) is where they compose.
//!
//! Spike simplification: DataBoundary and Group are absorbed into Workspace
//! memberships; CostCategory is absorbed into Tag. The real codebase splits
//! them per auth.md's three-flavors model.

pub mod attribution;
pub mod auth;
pub mod cost;
pub mod names;
pub mod provider;
pub mod request;
pub mod secret;
pub mod targets;
pub mod transport;
pub mod unified;
pub mod work;

// Re-export the newtypes at the domain root for ergonomic imports.
pub use names::{
    AnnotationKey, CallId, DimensionKey, DimensionValue, Hostname, PluginName, PolicyName,
    Reason, RoutePath, TagKey, TagValue, TenantName, ToolName, WorkspaceKindName,
};
