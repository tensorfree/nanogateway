//! Provider-agnostic helpers shared across the streaming parsers.
//!
//! v1 has only the SSE tokenizer (PR 9). Anthropic uses a closely-related
//! event-stream format with named events (`event: message_start`, ...);
//! that variant lives in `anthropic_messages` (PR 10) but reuses the same
//! [`sse`] line-tokenizing primitives.

pub mod sse;

use crate::loose::{ParseError, ParseErrorKind};
use nanogateway_genai_types::{GenAiKnownRole, GenAiRole};

/// Map a wire-format role string to a [`GenAiRole`]. Used by both the OpenAI
/// and Anthropic parsers — the four canonical roles overlap exactly, and an
/// empty string is treated as a missing field rather than a custom role.
pub fn role_to_genai(role: &str, errors: &mut Vec<ParseError>) -> GenAiRole {
    match role {
        "user" => GenAiKnownRole::User.into(),
        "assistant" => GenAiKnownRole::Assistant.into(),
        "tool" => GenAiKnownRole::Tool.into(),
        "system" => GenAiKnownRole::System.into(),
        "" => {
            errors.push(ParseError::kind(ParseErrorKind::MissingRequiredField));
            GenAiKnownRole::User.into()
        }
        other => {
            errors.push(ParseError::with_context(
                ParseErrorKind::UnknownRole,
                other.to_owned(),
            ));
            GenAiRole::Custom(other.to_owned())
        }
    }
}

pub enum Fallible<T> {
    Ok(T),
    Err(String),
}
