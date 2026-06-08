//! Config — pluggable provider abstraction.
//!
//! Per properties.md → Hot reload + abstracted config provider: the framework
//! consumes config events through a `ConfigManager` trait. The **static
//! "no hot reload" case is a degenerate event stream of length 1** — a file
//! provider reads the file at boot, emits one event, never emits again.
//! Same architecture as the hot-reload case; just fewer events.

pub mod file;
pub mod manager;
pub mod meta;
pub mod version;
