//! Newtype wrapper around `String` for user-defined names that must not
//! collide with the reserved `tensorzero::` namespace.
//!
//! Use [`UserIdentifier`] for fields where the user *creates* a named thing —
//! e.g. a provider key in `[providers.<name>]` or the `workspace` field on
//! a freshly-minted API key. These are namespaces the user owns, so values
//! containing `::` are rejected at deserialization: the `::` separator is
//! reserved for built-in resources (which live under `tensorzero::`).
//!
//! Do not use this type where the user *refers* to an existing resource
//! (e.g. a provider's `workspace_allowlist`) — those need to be able to
//! point at `tensorzero::` built-ins.

use serde::Deserialize;
use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;

/// Reserved separator. Any user-supplied identifier containing this substring
/// is rejected; the `::` separator is set aside for the `tensorzero::`
/// namespace that holds built-in resources.
pub const RESERVED_SEPARATOR: &str = "::";

/// A user-supplied identifier (provider key, rule name, tag key, workspace
/// name, …). See the module-level docs for when to use it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct UserIdentifier(String);

impl UserIdentifier {
    /// Borrows the inner value as a `&str`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Unwraps the newtype, returning the underlying `String`.
    pub fn into_inner(self) -> String {
        self.0
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "user-defined identifier must not contain the reserved `{RESERVED_SEPARATOR}` separator (reserved for the `tensorzero::` namespace); got `{value}`"
)]
pub struct UserIdentifierError {
    pub value: String,
}

fn validate(s: String) -> Result<UserIdentifier, UserIdentifierError> {
    if s.contains(RESERVED_SEPARATOR) {
        Err(UserIdentifierError { value: s })
    } else {
        Ok(UserIdentifier(s))
    }
}

impl TryFrom<String> for UserIdentifier {
    type Error = UserIdentifierError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        validate(s)
    }
}

impl TryFrom<&str> for UserIdentifier {
    type Error = UserIdentifierError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        validate(s.to_owned())
    }
}

impl fmt::Display for UserIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl AsRef<str> for UserIdentifier {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

// `Borrow<str>` is the contract that lets `HashMap<UserIdentifier, V>` be
// looked up with a plain `&str` key. String's `Hash` impl delegates to its
// `str`, so the hashes line up as Borrow requires.
impl Borrow<str> for UserIdentifier {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for UserIdentifier {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn accepts_plain_identifier() {
        let id: UserIdentifier = "my_rule".try_into().expect("valid");
        assert_eq!(id.as_str(), "my_rule");
    }

    #[test]
    fn rejects_reserved_prefix() {
        let err = UserIdentifier::try_from("tensorzero::secret").unwrap_err();
        assert_eq!(err.value, "tensorzero::secret");
    }

    #[test]
    fn rejects_bare_separator() {
        // The separator on its own is still off-limits — guards against future
        // sentinels named just `::`.
        assert!(UserIdentifier::try_from("::").is_err());
    }

    #[test]
    fn rejects_any_double_colon() {
        // Any `::` is off-limits, not just the `tensorzero::` prefix — the
        // separator itself is reserved.
        assert!(UserIdentifier::try_from("foo::bar").is_err());
        assert!(UserIdentifier::try_from("a::b::c").is_err());
        assert!(UserIdentifier::try_from("trailing::").is_err());
        assert!(UserIdentifier::try_from("::leading").is_err());
    }

    #[test]
    fn accepts_single_colon() {
        // A single colon is fine — only `::` is reserved.
        let id: UserIdentifier = "foo:bar".try_into().expect("valid");
        assert_eq!(id.as_str(), "foo:bar");
    }

    #[derive(Debug, Deserialize)]
    struct Wrap {
        id: UserIdentifier,
    }

    #[test]
    fn deserialize_accepts_normal() {
        let w: Wrap = toml::from_str(r#"id = "my_rule""#).expect("parse");
        assert_eq!(w.id.as_str(), "my_rule");
    }

    #[test]
    fn deserialize_rejects_reserved() {
        let err = toml::from_str::<Wrap>(r#"id = "tensorzero::reserved""#).unwrap_err();
        assert!(
            err.to_string().contains("tensorzero::"),
            "expected reserved-prefix error, got: {err}"
        );
    }

    #[test]
    fn hashmap_lookup_by_str() {
        // The whole point of `Borrow<str>` — `HashMap<UserIdentifier, V>`
        // must be indexable with a plain `&str` so callers don't have to
        // build a `UserIdentifier` just to look something up.
        let mut m: HashMap<UserIdentifier, u32> = HashMap::new();
        m.insert("openai".try_into().expect("valid"), 1);
        assert_eq!(m.get("openai"), Some(&1));
        assert_eq!(m["openai"], 1);
        assert!(m.contains_key("openai"));
    }

    #[test]
    fn deserialize_as_hashmap_key() {
        #[derive(Debug, Deserialize)]
        struct Wrapper {
            items: HashMap<UserIdentifier, u32>,
        }

        let w: Wrapper = toml::from_str(
            r#"
            [items]
            alpha = 1
            beta = 2
            "#,
        )
        .expect("parse");
        assert_eq!(w.items.get("alpha"), Some(&1));
        assert_eq!(w.items.get("beta"), Some(&2));

        let err = toml::from_str::<Wrapper>(
            r#"
            [items]
            "tensorzero::nope" = 1
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("tensorzero::"));
    }
}
