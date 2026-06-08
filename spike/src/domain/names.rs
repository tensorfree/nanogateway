//! TrafficKind newtypes — *string is not a type, it's an implementation detail*.
//!
//! Every leaf-level identifier / name in the domain has its own type. The
//! constraint is structural: a `PolicyName` cannot be passed where a `RoutePath`
//! is expected. Compile-time enforcement of the domain vocabulary.
//!
//! Pattern for every newtype:
//!   * `pub struct Foo(String)` — wraps the underlying value.
//!   * `Foo::new(impl Into<String>) -> Foo` — constructor.
//!   * `Foo::as_str(&self) -> &str` — read access.
//!   * `impl Display for Foo` — printable.
//!   * `#[derive(...)]` — equality + hashing for use in collections.
//!
//! Newtypes that need richer semantics (enums) live in their own files.

use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! newtype_string {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(s: impl Into<String>) -> Self { Self(s.into()) }
            pub fn as_str(&self) -> &str { &self.0 }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str { &self.0 }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self { Self(s.to_string()) }
        }

        impl From<String> for $name {
            fn from(s: String) -> Self { Self(s) }
        }
    };
}

newtype_string! {
    /// A per-call identifier — appears in audit, traces, scenarios.
    CallId
}
newtype_string! {
    /// The URL-pattern (or queue topic, gRPC method, …) that received the call.
    /// Per `targets.md` → "Ingress is not a concept", this is transport-layer
    /// implementation. The gateway treats it as an opaque addressable key.
    RoutePath
}
newtype_string! {
    /// A customer-authored Policy's name — appears on the Audit envelope, in
    /// DelegationSource, in PolicyFired entries.
    PolicyName
}
newtype_string! {
    /// Free-text human-readable reason — for short-circuit, deny, cancel.
    /// Not a code; not for switching on.
    Reason
}
newtype_string! {
    /// Tenant display name (separate from `TenantId` which is the structural key).
    TenantName
}
newtype_string! {
    /// Provider hostname (e.g. `api.anthropic.com`). Distinct type from `Region`
    /// because they answer different questions.
    Hostname
}
newtype_string! {
    /// An MCP tool name (e.g. `list_issues`). Distinct from a string so
    /// tool-allowlist policies cannot accidentally match against `PolicyName`
    /// or `PluginName`.
    ToolName
}
newtype_string! {
    /// The name a plugin registers under. Used in config + Composer.
    PluginName
}
newtype_string! {
    /// A middleware's name — the unit that appears in an evaluated chain (the
    /// request's path through the plugin DAG). Distinct from `PluginName`: one
    /// plugin can contribute several middlewares (e.g. `recorder` →
    /// `recorder-replay` / `recorder-record`).
    MiddlewareName
}
newtype_string! {
    /// A key in the audit envelope's `dimensions` map. Bounded-cardinality
    /// (per `properties.md` → Observability).
    DimensionKey
}
newtype_string! {
    /// The corresponding dimension value.
    DimensionValue
}
newtype_string! {
    /// A key in the per-call annotations bag (pricing emits one, etc).
    AnnotationKey
}
newtype_string! {
    /// A tag key (advisory, client-supplied per cost-and-usage.md).
    TagKey
}
newtype_string! {
    /// The corresponding tag value.
    TagValue
}
newtype_string! {
    /// Custom Workspace kind name — for kinds beyond the reserved set
    /// (Project / Environment / Compliance / Criticality).
    WorkspaceKindName
}

/// An HTTP status code — a domain value, not a naked `u16`. Keeping signatures
/// on this type means the representation can change without rippling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StatusCode(pub u16);

impl StatusCode {
    pub fn get(self) -> u16 {
        self.0
    }
}

impl fmt::Display for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The output-token ceiling on an LLM call — a domain value, not a naked `u32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MaxTokens(pub u32);

impl MaxTokens {
    pub fn get(self) -> u32 {
        self.0
    }
}
