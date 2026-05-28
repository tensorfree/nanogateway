//! Streaming LLM Wire Format adapter.
//!
//! Mocked — returns a deterministic delta sequence. In real impl this would
//! be an SSE client streaming from the upstream LLM API.

use crate::domain::unified::{Delta, UnifiedCall};

pub fn mock_stream(call: &UnifiedCall) -> Vec<Delta> {
    let prompt_len = call.messages.iter().map(|m| m.content.len()).sum::<usize>();
    vec![
        Delta { content: format!("[mock-stream] processed {} chars", prompt_len) },
        Delta { content: " — response chunk 1 — ".to_string() },
        Delta { content: "response chunk 2".to_string() },
    ]
}
