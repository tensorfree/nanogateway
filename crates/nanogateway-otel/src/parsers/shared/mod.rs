//! Provider-agnostic helpers shared across the parsers.

pub mod sse;

use crate::loose::{ParseError, ParseErrorKind};
use nanogateway_genai_types::{GenAiKnownRole, GenAiRole};
use serde::Deserialize;
use std::fmt::Write as _;

/// Map a wire-format role string to a [`GenAiRole`]. Used by both the OpenAI
/// and Anthropic parsers — the four canonical roles overlap exactly, and an
/// empty string is treated as a missing field rather than a custom role.
/// `default` is the role to fall back to on missing input — `User` for
/// request messages, `Assistant` for response messages.
pub fn role_to_genai(
    role: &str,
    default: GenAiKnownRole,
    role_ctx: &Context,
    errors: &mut Vec<ParseError>,
) -> GenAiRole {
    match role {
        "user" => GenAiKnownRole::User.into(),
        "assistant" => GenAiKnownRole::Assistant.into(),
        "tool" => GenAiKnownRole::Tool.into(),
        "system" => GenAiKnownRole::System.into(),
        "" => {
            errors.push(role_ctx.error_at_path(ParseErrorKind::MissingRequiredField));
            default.into()
        }
        other => {
            errors.push(role_ctx.error(ParseErrorKind::UnknownRole, other.to_owned()));
            GenAiRole::Custom(other.to_owned())
        }
    }
}

/// Per-field deserialization wrapper. `Fallible::Err` stores the error
/// message rather than the structured `D::Error` so the type stays
/// `Send + Sync` regardless of the deserializer used.
#[derive(Debug)]
pub enum Fallible<T> {
    Ok(T),
    Err(String),
}

impl<T> Fallible<T> {
    /// Borrow the inner value if present.
    pub fn as_ref_ok(&self) -> Option<&T> {
        match self {
            Fallible::Ok(v) => Some(v),
            Fallible::Err(_) => None,
        }
    }
}

/// Extract the inner value from an `Option<Fallible<T>>`, recording the
/// per-field error into `errors` with the JSON path from `ctx` prefixed
/// onto the error context.
///
/// Callers pass a [`Context`] already scoped to the field being extracted
/// (typically built with [`Context::with_field`]), so `extract` doesn't
/// need to know the field's name itself — it just renders whatever path
/// `ctx` carries.
pub trait FallibleOptionExt<T> {
    /// Return the inner value when `Some(Ok(_))`. When `Some(Err(msg))`,
    /// record an `UnexpectedShape` error carrying `<ctx-path>: <msg>` and
    /// return `None`. `None` passes through unchanged.
    fn extract(self, ctx: &Context, errors: &mut Vec<ParseError>) -> Option<T>;
}

impl<T> FallibleOptionExt<T> for Option<Fallible<T>> {
    fn extract(self, ctx: &Context, errors: &mut Vec<ParseError>) -> Option<T> {
        match self {
            Some(Fallible::Ok(v)) => Some(v),
            Some(Fallible::Err(msg)) => {
                errors.push(ctx.error(ParseErrorKind::UnexpectedShape, msg));
                None
            }
            None => None,
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Fallible<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match T::deserialize(deserializer) {
            Ok(v) => Ok(Fallible::Ok(v)),
            Err(e) => Ok(Fallible::Err(e.to_string())),
        }
    }
}

// =============================================================================
// Context — the JSON path threaded through stage 2
// =============================================================================

/// JSON path threaded through every [`IntoGenAi`] call.
///
/// `Context` is a pure value: [`with_field`](Self::with_field) and
/// [`with_index`](Self::with_index) return *fresh* `Context` instances
/// extended by a new path component, leaving the caller's context
/// untouched. Stage-2 implementors construct a child `Context` for each
/// field/index they descend into and pass it to the recursive call:
///
/// ```ignore
/// let messages_ctx = ctx.with_field("messages");
/// for (i, msg) in raw.into_iter().enumerate() {
///     msg.into_gen_ai(&messages_ctx.with_index(i), errors);
/// }
/// ```
///
/// Errors flow through a separate `&mut Vec<ParseError>` rather than the
/// `Context` itself, so the value-semantics of `with_field`/`with_index`
/// don't fork the error sink. Use [`error`](Self::error) /
/// [`error_at_path`](Self::error_at_path) to build a `ParseError` whose
/// context is automatically prefixed with this path.
///
/// [`IntoGenAi`]: crate::extractor::IntoGenAi
#[derive(Debug, Clone, Default)]
pub struct Context {
    path: Vec<PathSegment>,
}

#[derive(Clone, Debug)]
enum PathSegment {
    Field(String),
    Index(usize),
}

impl Context {
    /// An empty path — the root of the typed mirror.
    pub fn new() -> Self {
        Self::default()
    }

    /// A new `Context` whose path is `self.path + name`.
    pub fn with_field(&self, name: &str) -> Self {
        let mut path = self.path.clone();
        path.push(PathSegment::Field(name.to_owned()));
        Self { path }
    }

    /// A new `Context` whose path is `self.path + [idx]`.
    pub fn with_index(&self, idx: usize) -> Self {
        let mut path = self.path.clone();
        path.push(PathSegment::Index(idx));
        Self { path }
    }

    /// Render the current accumulated path: `messages[0].tool_calls[2].id`.
    pub fn current_path(&self) -> String {
        let mut out = String::new();
        for seg in &self.path {
            match seg {
                PathSegment::Field(name) => {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(name);
                }
                PathSegment::Index(i) => {
                    let _ = write!(out, "[{i}]");
                }
            }
        }
        out
    }

    /// Build a [`ParseError`] whose `context` is `<current-path>: <msg>`.
    /// Used for failures with an attached payload (the bare serde error
    /// from `Fallible`, an unknown finish-reason string, etc.).
    pub fn error(&self, kind: ParseErrorKind, msg: impl Into<String>) -> ParseError {
        let msg = msg.into();
        let path = self.current_path();
        let context = if path.is_empty() {
            msg
        } else if msg.is_empty() {
            path
        } else {
            format!("{path}: {msg}")
        };
        ParseError::with_context(kind, context)
    }

    /// Build a [`ParseError`] whose `context` is the current path alone.
    /// Used for failures that don't have a separate payload (e.g.
    /// `MissingRequiredField`).
    pub fn error_at_path(&self, kind: ParseErrorKind) -> ParseError {
        let path = self.current_path();
        if path.is_empty() {
            ParseError::kind(kind)
        } else {
            ParseError::with_context(kind, path)
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_path_renders_field_and_index_segments() {
        let ctx = Context::new()
            .with_field("messages")
            .with_index(0)
            .with_field("tool_calls")
            .with_index(2);
        assert_eq!(ctx.current_path(), "messages[0].tool_calls[2]");
    }

    #[test]
    fn with_field_does_not_mutate_parent() {
        let parent = Context::new().with_field("messages");
        let child = parent.with_index(0);
        assert_eq!(parent.current_path(), "messages");
        assert_eq!(child.current_path(), "messages[0]");
    }

    #[test]
    fn empty_context_has_empty_path() {
        let ctx = Context::new();
        assert_eq!(ctx.current_path(), "");
    }

    #[test]
    fn error_prefixes_path() {
        let ctx = Context::new().with_field("messages").with_index(1);
        let err = ctx.error(ParseErrorKind::UnknownRole, "moderator");
        assert_eq!(err.kind, ParseErrorKind::UnknownRole);
        assert_eq!(err.context.as_deref(), Some("messages[1]: moderator"));
    }

    #[test]
    fn error_with_empty_path_uses_bare_message() {
        let ctx = Context::new();
        let err = ctx.error(ParseErrorKind::Other, "boom");
        assert_eq!(err.context.as_deref(), Some("boom"));
    }

    #[test]
    fn error_at_path_uses_path_only() {
        let ctx = Context::new().with_field("role");
        let err = ctx.error_at_path(ParseErrorKind::MissingRequiredField);
        assert_eq!(err.context.as_deref(), Some("role"));
    }

    #[test]
    fn error_at_path_root_has_no_context() {
        let ctx = Context::new();
        let err = ctx.error_at_path(ParseErrorKind::MissingRequiredField);
        assert!(err.context.is_none());
    }

    #[test]
    fn extract_records_path_for_fallible_err() {
        let ctx = Context::new()
            .with_field("messages")
            .with_index(0)
            .with_field("temperature");
        let mut errors = Vec::new();
        let fallible: Option<Fallible<f64>> = Some(Fallible::Err("expected f64".into()));
        let v = fallible.extract(&ctx, &mut errors);
        assert!(v.is_none());
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].context.as_deref(),
            Some("messages[0].temperature: expected f64"),
        );
    }

    #[test]
    fn extract_passes_through_ok_and_none() {
        let ctx = Context::new().with_field("count");
        let mut errors = Vec::new();
        assert_eq!(Some(Fallible::Ok(7u32)).extract(&ctx, &mut errors), Some(7),);
        let none: Option<Fallible<u32>> = None;
        assert_eq!(none.extract(&ctx, &mut errors), None);
        assert!(errors.is_empty());
    }
}
