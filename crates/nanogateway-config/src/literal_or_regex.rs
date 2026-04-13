use serde::{Deserialize, Serialize};
use std::fmt;

/// A string that is either a literal or a regex.
///
/// - `"foo"` → `LiteralOrRegex::Literal("foo")`
/// - `"regex::^gpt-.*"` → `LiteralOrRegex::Regex("^gpt-.*")`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiteralOrRegex {
    Literal(String),
    Regex(String),
}

const REGEX_PREFIX: &str = "regex::";

impl LiteralOrRegex {
    pub fn parse(s: &str) -> Self {
        if let Some(re) = s.strip_prefix(REGEX_PREFIX) {
            LiteralOrRegex::Regex(re.to_owned())
        } else {
            LiteralOrRegex::Literal(s.to_owned())
        }
    }
}

impl fmt::Display for LiteralOrRegex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LiteralOrRegex::Literal(s) => f.write_str(s),
            LiteralOrRegex::Regex(r) => write!(f, "{REGEX_PREFIX}{r}"),
        }
    }
}

impl<'de> Deserialize<'de> for LiteralOrRegex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(LiteralOrRegex::parse(&s))
    }
}

impl Serialize for LiteralOrRegex {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_literal() {
        assert_eq!(
            LiteralOrRegex::parse("gpt-4o"),
            LiteralOrRegex::Literal("gpt-4o".into())
        );
    }

    #[test]
    fn test_parse_wildcard_literal() {
        assert_eq!(
            LiteralOrRegex::parse("*"),
            LiteralOrRegex::Literal("*".into())
        );
    }

    #[test]
    fn test_parse_regex() {
        assert_eq!(
            LiteralOrRegex::parse("regex::^gpt-.*"),
            LiteralOrRegex::Regex("^gpt-.*".into())
        );
    }

    #[test]
    fn test_parse_regex_empty() {
        assert_eq!(
            LiteralOrRegex::parse("regex::"),
            LiteralOrRegex::Regex(String::new())
        );
    }

    #[test]
    fn test_parse_literal_with_prefix_substring() {
        // "regex:" (single colon) is not the prefix — treated as literal
        assert_eq!(
            LiteralOrRegex::parse("regex:foo"),
            LiteralOrRegex::Literal("regex:foo".into())
        );
    }

    #[test]
    fn test_display_literal() {
        assert_eq!(
            LiteralOrRegex::Literal("gpt-4o".into()).to_string(),
            "gpt-4o"
        );
    }

    #[test]
    fn test_display_regex() {
        assert_eq!(
            LiteralOrRegex::Regex("^gpt-.*".into()).to_string(),
            "regex::^gpt-.*"
        );
    }

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Wrapper {
        pattern: LiteralOrRegex,
    }

    #[test]
    fn test_serde_roundtrip_literal() {
        let w = Wrapper {
            pattern: LiteralOrRegex::Literal("gpt-4o".into()),
        };
        let serialized = toml::to_string(&w).expect("serialize");
        let deserialized: Wrapper = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(w, deserialized);
    }

    #[test]
    fn test_serde_roundtrip_regex() {
        let w = Wrapper {
            pattern: LiteralOrRegex::Regex("^gpt-.*".into()),
        };
        let serialized = toml::to_string(&w).expect("serialize");
        let deserialized: Wrapper = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(w, deserialized);
    }

    #[test]
    fn test_deserialize_from_toml_string() {
        let toml_str = r#"pattern = "regex::^claude-.*""#;
        let w: Wrapper = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(w.pattern, LiteralOrRegex::Regex("^claude-.*".into()));
    }
}
