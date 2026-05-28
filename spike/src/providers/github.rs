//! GitHub MCP — a code-owned provider unit of a *different kind* (crate
//! stand-in: `nanogateway-provider-github-mcp`).
//!
//! Proves F13/F14 hold across kinds: an MCP server has no "wire format" or
//! "model catalog" — it has a transport (stdio) and a tool set. Config still
//! only says `use = "github", at = "<path>"`; the tools and transport are facts
//! the crate owns.

use crate::domain::names::{Hostname, RoutePath, ToolName};
use crate::domain::provider::{McpServer, Provider};
use crate::domain::targets::ProviderId;
use crate::domain::transport::Transport;

use super::ProviderRegistry;

pub const KEY: &str = "github";

pub fn register(r: &mut ProviderRegistry) {
    r.register(KEY, build);
}

pub fn build() -> Box<dyn Provider> {
    Box::new(McpServer {
        id: ProviderId(KEY.to_string()),
        hostname: Hostname::new("mcp.github.local"),
        transport: Transport::STDIO,
        tools: ["list_issues", "create_issue", "search_code"]
            .into_iter()
            .map(ToolName::new)
            .collect(),
        sdk_paths: vec![RoutePath::new("/mcp")],
    })
}

// Link-time self-registration (FINDING F18): no central list names this provider.
inventory::submit! { crate::providers::ProviderRegistrar(register) }
