//! Provider-agnostic helpers shared across the streaming parsers.
//!
//! v1 has only the SSE tokenizer (PR 9). Anthropic uses a closely-related
//! event-stream format with named events (`event: message_start`, ...);
//! that variant lives in `anthropic_messages` (PR 10) but reuses the same
//! [`sse`] line-tokenizing primitives.

pub mod sse;
