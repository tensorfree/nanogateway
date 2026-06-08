//! Provider-agnostic helpers shared across the streaming parsers.
//!
//! v1 has only the SSE tokenizer (PR 9). Anthropic uses a closely-related
//! event-stream format with named events (`event: message_start`, ...);
//! that variant lives in `anthropic_messages` (PR 10) but reuses the same
//! [`sse`] line-tokenizing primitives.

pub mod sse;

use crate::loose::{Fallible, ParseErr, ParseErrorKind};
use nanogateway_genai_types::{GenAiKnownRole, GenAiRole};

// =============================================================================
// Helpers — unwrap / propagate Fallible
// =============================================================================

/// Drop `Fallible::Err` to `None`, keeping `Fallible::Ok` value of an
/// `Option<Fallible<T>>`. Used by stage-2 mappers to extract a usable
/// payload while letting the side-channel `ParseErrorScope` carry the error.
pub fn opt_into_ok<T>(f: Option<Fallible<T>>) -> Option<T> {
    f.and_then(Fallible::into_ok)
}

/// Wrap an `Option<T>` as `Option<Fallible<T>>` for output. Used when the
/// downstream value is freshly constructed in stage-2 (no parse error to
/// preserve).
pub fn wrap_ok<T>(v: Option<T>) -> Option<Fallible<T>> {
    v.map(Fallible::Ok)
}

/// `Some(Fallible::Ok(v))` if `v` is non-empty; `None` otherwise. Used for
/// collection fields that drop entirely when the parser produced nothing.
pub fn ok_nonempty<T>(v: Vec<T>) -> Option<Fallible<Vec<T>>> {
    if v.is_empty() {
        None
    } else {
        Some(Fallible::Ok(v))
    }
}

/// Map a wire-format role string to a [`GenAiRole`]. Used by both the OpenAI
/// and Anthropic parsers — the four canonical roles overlap exactly, and an
/// empty string is treated as a missing field rather than a custom role.
pub fn role_to_genai(role: &str) -> GenAiRole {
    match role {
        "user" => GenAiKnownRole::User.into(),
        "assistant" => GenAiKnownRole::Assistant.into(),
        "tool" => GenAiKnownRole::Tool.into(),
        "system" => GenAiKnownRole::System.into(),
        "" => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            GenAiKnownRole::User.into()
        }
        other => {
            ParseErr::capture_with_context(ParseErrorKind::UnknownRole, other.to_owned());
            GenAiRole::Custom(other.to_owned())
        }
    }
}

// =============================================================================
// Test helpers — Fallible unwrapping for assertions
// =============================================================================

#[cfg(test)]
pub(crate) mod test_helpers {
    use crate::loose::{Fallible, Loose};
    use crate::parts::{
        ChatCompletionRequestParts, ChatCompletionResponseParts, EmbeddingsRequestParts,
        EmbeddingsResponseParts, RequestParts, ResponseParts,
    };

    /// Extract `&T` from `Option<Fallible<T>>` or panic. Test-only convenience.
    #[expect(
        clippy::ref_option,
        reason = "test helper borrows an Option field in place; callers pass &field"
    )]
    pub(crate) fn opt_ok<T>(f: &Option<Fallible<T>>) -> &T {
        f.as_ref()
            .and_then(Fallible::as_ok)
            .expect("expected Some(Fallible::Ok(_))")
    }

    /// Unwrap `Fallible::Ok` for assertion purposes; panic on `Err`.
    pub(crate) fn unwrap_ok<T>(f: Fallible<T>) -> T {
        match f {
            Fallible::Ok(v) => v,
            Fallible::Err(e) => panic!("expected Ok, got Err: {e:?}"),
        }
    }

    /// Project a `Loose<RequestParts>` into the chat-completion variant,
    /// preserving accumulated parse errors. Panics if the variant is not
    /// [`RequestParts::ChatCompletion`].
    pub(crate) fn loose_chat(loose: Loose<RequestParts>) -> Loose<ChatCompletionRequestParts> {
        let Loose { value, errors } = loose;
        Loose {
            value: value
                .into_chat_completion()
                .expect("expected RequestParts::ChatCompletion"),
            errors,
        }
    }

    /// Project a `Loose<RequestParts>` into the embeddings variant,
    /// preserving accumulated parse errors. Panics if the variant is not
    /// [`RequestParts::Embeddings`].
    pub(crate) fn loose_embeddings(loose: Loose<RequestParts>) -> Loose<EmbeddingsRequestParts> {
        let Loose { value, errors } = loose;
        Loose {
            value: value
                .into_embeddings()
                .expect("expected RequestParts::Embeddings"),
            errors,
        }
    }

    /// Project a `Loose<ResponseParts>` into the chat-completion variant.
    /// Panics if the variant is not [`ResponseParts::ChatCompletion`].
    pub(crate) fn loose_chat_response(
        loose: Loose<ResponseParts>,
    ) -> Loose<ChatCompletionResponseParts> {
        let Loose { value, errors } = loose;
        Loose {
            value: value
                .into_chat_completion()
                .expect("expected ResponseParts::ChatCompletion"),
            errors,
        }
    }

    /// Project a `Loose<ResponseParts>` into the embeddings variant.
    /// Panics if the variant is not [`ResponseParts::Embeddings`].
    pub(crate) fn loose_embeddings_response(
        loose: Loose<ResponseParts>,
    ) -> Loose<EmbeddingsResponseParts> {
        let Loose { value, errors } = loose;
        Loose {
            value: value
                .into_embeddings()
                .expect("expected ResponseParts::Embeddings"),
            errors,
        }
    }
}
