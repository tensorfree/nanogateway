//! Newtype wrapper around `String` for user-defined names that must not
//! collide with the reserved `tensorzero::` namespace.
//!
//! Use [`UserIdentifier`] for fields where the user *creates* a named thing —
//! a provider key in `[providers.<name>]`, a rate-limit rule name in
//! `[rate_limiting.rules.<name>]`, a `tag_key` declared by a rule, the
//! `workspace` field on a freshly-minted API key. These are namespaces the
//! user owns, so values starting with `tensorzero::` are rejected at
//! deserialization to keep that prefix reserved for built-in resources and
//! sentinels (e.g. `tensorzero::each`, `tensorzero::total`).
//!
//! Do not use this type where the user *refers* to an existing resource (e.g.
//! a provider's `workspace_allowlist`, or a `workspace` selector inside a
//! rate-limit scope) — those need to be able to point at `tensorzero::`
//! built-ins.

use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;

/// Reserved namespace prefix. Anything starting with this is off-limits for
/// user-supplied identifiers.
pub const RESERVED_PREFIX: &str = "tensorzero::";

/// A user-supplied identifier (provider key, rule name, tag key, workspace
/// name, …). See the module-level docs for when to use it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    "user-defined identifier must not start with the reserved `{RESERVED_PREFIX}` prefix; got `{value}`"
)]
pub struct UserIdentifierError {
    pub value: String,
}

fn validate(s: String) -> Result<UserIdentifier, UserIdentifierError> {
    if s.starts_with(RESERVED_PREFIX) {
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
    fn rejects_bare_prefix() {
        // The prefix on its own is still off-limits — guards against future
        // sentinels named just `tensorzero::`.
        assert!(UserIdentifier::try_from("tensorzero::").is_err());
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
    fn serialize_round_trips() {
        let id: UserIdentifier = "rule1".try_into().expect("valid");
        let s = toml::Value::try_from(&id).expect("serialize");
        assert_eq!(s.as_str(), Some("rule1"));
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
