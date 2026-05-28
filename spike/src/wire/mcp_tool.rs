//! Request/response MCP tool Wire Format adapter.
//!
//! Mocked — single-shot invocation returning a JSON result. In real impl
//! this would be an MCP client (JSON-RPC over Streamable HTTP / stdio / SSE).

use serde_json::json;

use crate::domain::unified::{SingleResponse, UnifiedCall};

pub fn mock_invoke(call: &UnifiedCall) -> SingleResponse {
    let tool = call
        .tool
        .as_ref()
        .map(|t| t.name.as_str())
        .unwrap_or("unknown");
    SingleResponse {
        content: json!({ "tool": tool, "result": "ok", "items": [] }),
        tokens_in: 0,
        tokens_out: 0,
    }
}
