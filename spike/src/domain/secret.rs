//! Secret — a string whose plaintext NEVER reaches a log, trace, or audit record.
//!
//! Credentials flow through the gateway as `Action`s, and `Action`s serialize into the
//! decision trace + the audit envelope. A raw secret in an `Action` therefore leaks
//! into audit. `Secret` makes that **impossible by construction**: everywhere it could
//! be observed (`Serialize`, `Debug`) it renders as an **audit-safe hint** — a `…`-
//! prefixed last-4 fingerprint (`…eway`), never the plaintext. The full value is
//! reachable through exactly ONE method — [`Secret::expose`] — so every place that
//! touches the plaintext is greppable and intentional (the executor injecting it on the
//! wire, and nowhere else).
//!
//! Why a hint, not a constant `"<redacted>"`: a constant is the same for every key, so
//! an audit (or a test) can't tell *which* secret was used — useless when several keys
//! are in play. The last-4 fingerprint distinguishes them (a different key → a different
//! hint) while still never revealing the value. Short secrets (< 8 chars), which last-4
//! would expose too much of, are fully hidden as `…`.

use serde::Serialize;

/// A redaction-by-default secret. Holds the plaintext; shows only an audit-safe hint to
/// every observer. `expose()` is the only door to the plaintext.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The ONLY way to read the plaintext — named loudly so its (few, intentional)
    /// call sites are easy to audit by grep. The executor calls this to put the secret
    /// on the wire; nothing else should.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// An **audit-safe fingerprint** — `…` + the last 4 characters (`…eway`). The
    /// standard "key hint" pattern (Stripe/AWS show the last 4): enough to confirm
    /// *which* resolved secret was used — in an audit record, or in a test — WITHOUT
    /// exposing it. This is what `Serialize`/`Debug` render. A secret shorter than 8
    /// chars (where last-4 would reveal half or more) is fully hidden as `…`, so the
    /// bounded-disclosure promise is structural, not length-dependent.
    pub fn hint(&self) -> String {
        let n = self.0.chars().count();
        if n < 8 {
            return "…".to_string();
        }
        let suffix: String = self.0.chars().skip(n - 4).collect();
        format!("…{suffix}")
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.hint())
    }
}

impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hint())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_only_a_hint_never_the_plaintext() {
        let s = Secret::new("sk-super-secret"); // 15 chars → last-4 = "cret"
        assert_eq!(s.expose(), "sk-super-secret", "the executor can read the plaintext");
        assert_eq!(format!("{s:?}"), "…cret", "Debug shows only the hint");
        assert_eq!(serde_json::to_string(&s).unwrap(), "\"…cret\"", "JSON/audit shows only the hint");
        // The fingerprint distinguishes keys, but the value never leaks.
        assert!(!format!("{s:?}").contains("sk-super"), "no plaintext via Debug");
        assert!(!serde_json::to_string(&s).unwrap().contains("super"), "no plaintext in audit");
    }

    #[test]
    fn short_secrets_are_fully_hidden() {
        // < 8 chars: last-4 would reveal too much, so the hint is just `…`.
        assert_eq!(Secret::new("pin123").hint(), "…");
        assert_eq!(Secret::new("").hint(), "…");
        // distinct long keys → distinct hints (the whole point).
        assert_ne!(Secret::new("sk-live-prod").hint(), Secret::new("sk-test-dev").hint());
    }
}
