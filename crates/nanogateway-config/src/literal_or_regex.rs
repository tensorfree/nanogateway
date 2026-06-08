use crate::route::Route;
use http::Method;
use regex::Regex;
use serde::Deserialize;
use std::fmt;

/// A string that is either a literal or a regex.
///
/// - `"foo"` → `LiteralOrRegex::Literal("foo")`
/// - `"regex::^gpt-.*"` → `LiteralOrRegex::Regex("^gpt-.*")` (precompiled)
#[derive(Debug, Clone)]
pub enum LiteralOrRegex {
    Literal(String),
    Regex(CompiledRegex),
}

const REGEX_PREFIX: &str = "regex::";

#[derive(Debug, Clone)]
pub struct CompiledRegex {
    pattern: String,
    regex: Regex,
}

impl LiteralOrRegex {
    pub fn parse(s: &str) -> Result<Self, regex::Error> {
        if let Some(re) = s.strip_prefix(REGEX_PREFIX) {
            Self::regex(re)
        } else {
            Ok(LiteralOrRegex::Literal(s.to_owned()))
        }
    }

    pub fn regex(pattern: impl Into<String>) -> Result<Self, regex::Error> {
        let pattern = pattern.into();
        let regex = Regex::new(&pattern)?;
        Ok(LiteralOrRegex::Regex(CompiledRegex { pattern, regex }))
    }

    /// Returns a pattern that matches any value.
    ///
    /// # Panics
    ///
    /// Panics if the hardcoded catch-all regex fails to compile, which cannot happen.
    #[expect(clippy::expect_used, reason = "hardcoded catch-all regex is valid")]
    pub fn match_all() -> Self {
        Self::regex(".*").expect("internal regex pattern should always compile")
    }

    /// Returns `true` if `value` matches this pattern.
    /// Literals require an exact match. Regexes use `is_match` (substring match by default;
    /// use `^` and `$` anchors for full match).
    pub fn matches(&self, value: &str) -> bool {
        match self {
            LiteralOrRegex::Literal(s) => s == value,
            LiteralOrRegex::Regex(compiled_regex) => compiled_regex.regex.is_match(value),
        }
    }

    /// If this is a regex with a capture group and it matches `value`, returns the
    /// first capture group. Returns `None` for literals or regexes without captures.
    pub fn capture<'a>(&self, value: &'a str) -> Option<&'a str> {
        match self {
            LiteralOrRegex::Literal(_) => None,
            LiteralOrRegex::Regex(compiled_regex) => compiled_regex
                .regex
                .captures(value)?
                .get(1)
                .map(|m| m.as_str()),
        }
    }

    /// If this is a regex that matches `value` and a capture group with the given
    /// `name` participated in that match, returns the captured slice. Returns
    /// `None` for literals, for regexes without a group of that name, or when the
    /// regex matches but the named group did not capture (e.g. an optional group
    /// inside an alternation).
    pub fn capture_named<'a>(&self, value: &'a str, name: &str) -> Option<&'a str> {
        match self {
            LiteralOrRegex::Literal(_) => None,
            LiteralOrRegex::Regex(compiled_regex) => compiled_regex
                .regex
                .captures(value)?
                .name(name)
                .map(|m| m.as_str()),
        }
    }

    /// Returns `true` if this is a regex that declares a capture group with the
    /// given `name`. Used at config-load time to validate references to named
    /// capture groups (e.g. `region_capture_group`). Literals never declare
    /// named groups.
    pub fn has_capture_name(&self, name: &str) -> bool {
        match self {
            LiteralOrRegex::Literal(_) => false,
            LiteralOrRegex::Regex(compiled_regex) => compiled_regex
                .regex
                .capture_names()
                .flatten()
                .any(|n| n == name),
        }
    }
}

/// Returns `true` if `value` is permitted by the given allowlist and denylist.
///
/// - `None` allowlist = allow all. `Some([])` allowlist = deny all.
/// - `None` denylist = deny nothing. The denylist takes precedence over the allowlist.
pub fn is_allowed(
    value: &str,
    allowlist: Option<&[LiteralOrRegex]>,
    denylist: Option<&[LiteralOrRegex]>,
) -> bool {
    let allowed = allowlist.is_none_or(|list| list.iter().any(|p| p.matches(value)));
    let denied = denylist.is_some_and(|list| list.iter().any(|p| p.matches(value)));
    allowed && !denied
}

/// Returns `true` if `(method, path)` is permitted by the given allowlist and denylist.
///
/// - `None` allowlist = allow all. `Some([])` allowlist = deny all.
/// - `None` denylist = deny nothing. The denylist takes precedence over the allowlist.
/// - A route entry with `method = None` matches any HTTP method; with
///   `method = Some(m)` it matches only when the request method equals `m`.
pub fn is_route_allowed(
    method: &Method,
    path: &str,
    allowlist: Option<&[Route]>,
    denylist: Option<&[Route]>,
) -> bool {
    let allowed = allowlist.is_none_or(|list| list.iter().any(|r| r.matches(method, path)));
    let denied = denylist.is_some_and(|list| list.iter().any(|r| r.matches(method, path)));
    allowed && !denied
}

impl fmt::Display for LiteralOrRegex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LiteralOrRegex::Literal(s) => f.write_str(s),
            LiteralOrRegex::Regex(compiled_regex) => {
                write!(f, "{REGEX_PREFIX}{}", compiled_regex.pattern)
            }
        }
    }
}

impl<'de> Deserialize<'de> for LiteralOrRegex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        LiteralOrRegex::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl PartialEq for LiteralOrRegex {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (LiteralOrRegex::Literal(left), LiteralOrRegex::Literal(right)) => left == right,
            (LiteralOrRegex::Regex(left), LiteralOrRegex::Regex(right)) => {
                left.pattern == right.pattern
            }
            _ => false,
        }
    }
}

impl Eq for LiteralOrRegex {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_literal() {
        assert_eq!(
            LiteralOrRegex::parse("gpt-4o").expect("valid literal"),
            LiteralOrRegex::Literal("gpt-4o".into())
        );
    }

    #[test]
    fn test_parse_wildcard_literal() {
        assert_eq!(
            LiteralOrRegex::parse("*").expect("valid literal"),
            LiteralOrRegex::Literal("*".into())
        );
    }

    #[test]
    fn test_parse_regex() {
        assert_eq!(
            LiteralOrRegex::parse("regex::^gpt-.*").expect("valid regex"),
            LiteralOrRegex::regex("^gpt-.*").expect("valid regex")
        );
    }

    #[test]
    fn test_parse_regex_empty() {
        assert_eq!(
            LiteralOrRegex::parse("regex::").expect("valid regex"),
            LiteralOrRegex::regex("").expect("valid regex")
        );
    }

    #[test]
    fn test_parse_literal_with_prefix_substring() {
        // "regex:" (single colon) is not the prefix — treated as literal
        assert_eq!(
            LiteralOrRegex::parse("regex:foo").expect("valid literal"),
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
            LiteralOrRegex::regex("^gpt-.*")
                .expect("valid regex")
                .to_string(),
            "regex::^gpt-.*"
        );
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Wrapper {
        pattern: LiteralOrRegex,
    }

    #[test]
    fn test_deserialize_from_toml_string() {
        let toml_str = r#"pattern = "regex::^claude-.*""#;
        let w: Wrapper = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(
            w.pattern,
            LiteralOrRegex::regex("^claude-.*").expect("valid regex")
        );
    }

    // --- matches ---

    #[test]
    fn test_matches_literal_exact() {
        assert!(
            LiteralOrRegex::Literal("/v1/chat/completions".into()).matches("/v1/chat/completions")
        );
    }

    #[test]
    fn test_matches_literal_no_partial() {
        assert!(!LiteralOrRegex::Literal("/v1/chat".into()).matches("/v1/chat/completions"));
    }

    #[test]
    fn test_matches_regex_full() {
        assert!(
            LiteralOrRegex::regex(".*")
                .expect("valid regex")
                .matches("/v1/chat/completions")
        );
    }

    #[test]
    fn test_matches_regex_substring() {
        // Unanchored regex matches substrings.
        assert!(
            LiteralOrRegex::regex("chat")
                .expect("valid regex")
                .matches("/v1/chat/completions")
        );
        // User can anchor explicitly for full match.
        assert!(
            !LiteralOrRegex::regex("^chat$")
                .expect("valid regex")
                .matches("/v1/chat/completions")
        );
    }

    #[test]
    fn test_matches_regex_pattern() {
        assert!(
            LiteralOrRegex::regex("/v1/.*")
                .expect("valid regex")
                .matches("/v1/chat/completions")
        );
        assert!(
            !LiteralOrRegex::regex("/v1/.*")
                .expect("valid regex")
                .matches("/v2/chat/completions")
        );
    }

    #[test]
    fn test_parse_regex_invalid_fails() {
        assert!(LiteralOrRegex::parse("regex::[invalid").is_err());
    }

    #[test]
    fn test_deserialize_invalid_regex_fails() {
        let toml_str = r#"pattern = "regex::[invalid""#;
        assert!(toml::from_str::<Wrapper>(toml_str).is_err());
    }

    // --- is_allowed ---

    #[test]
    fn test_is_allowed_none_allows_all() {
        assert!(is_allowed("/v1/chat/completions", None, None));
    }

    #[test]
    fn test_is_allowed_explicit_allowlist() {
        let allowlist = vec![LiteralOrRegex::match_all()];
        assert!(is_allowed("/v1/chat/completions", Some(&allowlist), None));
    }

    #[test]
    fn test_is_allowed_empty_allowlist_denies() {
        assert!(!is_allowed("/v1/chat/completions", Some(&[]), None));
    }

    #[test]
    fn test_is_allowed_denylist_overrides_allowlist() {
        let allowlist = vec![LiteralOrRegex::match_all()];
        let denylist = vec![LiteralOrRegex::Literal("/v1/chat/completions".into())];
        assert!(!is_allowed(
            "/v1/chat/completions",
            Some(&allowlist),
            Some(&denylist)
        ));
        assert!(is_allowed("/v1/models", Some(&allowlist), Some(&denylist)));
    }

    #[test]
    fn test_is_allowed_denylist_only() {
        let denylist = vec![LiteralOrRegex::Literal("/v1/admin".into())];
        // `None` allowlist = allow all, but denylist blocks specific routes.
        assert!(!is_allowed("/v1/admin", None, Some(&denylist)));
        assert!(is_allowed("/v1/models", None, Some(&denylist)));
    }

    #[test]
    fn test_is_allowed_literal_allowlist() {
        let allowlist = vec![
            LiteralOrRegex::Literal("/v1/chat/completions".into()),
            LiteralOrRegex::Literal("/v1/models".into()),
        ];
        assert!(is_allowed("/v1/chat/completions", Some(&allowlist), None));
        assert!(is_allowed("/v1/models", Some(&allowlist), None));
        assert!(!is_allowed("/v1/embeddings", Some(&allowlist), None));
    }

    // --- capture ---

    #[test]
    fn test_capture_with_group() {
        let pat = LiteralOrRegex::regex("/v1beta/models/([^/:]+):generateContent").expect("valid");
        assert_eq!(
            pat.capture("/v1beta/models/gemini-2.5-flash:generateContent"),
            Some("gemini-2.5-flash")
        );
    }

    #[test]
    fn test_capture_no_match() {
        let pat = LiteralOrRegex::regex("/v1beta/models/([^/:]+):generateContent").expect("valid");
        assert_eq!(pat.capture("/v1/chat/completions"), None);
    }

    #[test]
    fn test_capture_no_group() {
        let pat = LiteralOrRegex::regex("/v1/chat/completions").expect("valid");
        assert_eq!(pat.capture("/v1/chat/completions"), None);
    }

    #[test]
    fn test_capture_literal_returns_none() {
        let pat = LiteralOrRegex::Literal("/v1/chat/completions".into());
        assert_eq!(pat.capture("/v1/chat/completions"), None);
    }

    #[test]
    fn test_is_allowed_regex_denylist() {
        let denylist = vec![LiteralOrRegex::regex("/v1/admin.*").expect("valid regex")];
        assert!(is_allowed("/v1/chat/completions", None, Some(&denylist)));
        assert!(!is_allowed("/v1/admin/users", None, Some(&denylist)));
    }

    // --- is_route_allowed ---

    #[test]
    fn is_route_allowed_none_allows_all() {
        assert!(is_route_allowed(&Method::POST, "/v1/x", None, None));
    }

    #[test]
    fn is_route_allowed_empty_allowlist_denies() {
        assert!(!is_route_allowed(&Method::POST, "/v1/x", Some(&[]), None));
    }

    #[test]
    fn is_route_allowed_method_specific_allow() {
        let allow = vec![Route {
            method: Some(Method::GET),
            path: LiteralOrRegex::Literal("/health".into()),
        }];
        assert!(is_route_allowed(
            &Method::GET,
            "/health",
            Some(&allow),
            None
        ));
        assert!(!is_route_allowed(
            &Method::POST,
            "/health",
            Some(&allow),
            None
        ));
        assert!(!is_route_allowed(
            &Method::GET,
            "/other",
            Some(&allow),
            None
        ));
    }

    #[test]
    fn is_route_allowed_method_specific_deny() {
        let deny = vec![Route {
            method: Some(Method::POST),
            path: LiteralOrRegex::Literal("/echo".into()),
        }];
        assert!(is_route_allowed(&Method::GET, "/echo", None, Some(&deny)));
        assert!(!is_route_allowed(&Method::POST, "/echo", None, Some(&deny)));
    }

    #[test]
    fn is_route_allowed_denylist_overrides_allowlist() {
        let allow = vec![Route::path_only(
            LiteralOrRegex::regex(".*").expect("valid"),
        )];
        let deny = vec![Route {
            method: Some(Method::POST),
            path: LiteralOrRegex::Literal("/v1/x".into()),
        }];
        assert!(!is_route_allowed(
            &Method::POST,
            "/v1/x",
            Some(&allow),
            Some(&deny)
        ));
        // GET is still allowed via the wildcard allowlist.
        assert!(is_route_allowed(
            &Method::GET,
            "/v1/x",
            Some(&allow),
            Some(&deny)
        ));
    }

    // --- capture_named / has_capture_name ---

    #[test]
    fn test_capture_named_extracts_named_group() {
        let pat =
            LiteralOrRegex::regex("/regions/(?<region>[^/]+)/model/(?<model>[^/]+)/converse$")
                .expect("valid");
        assert_eq!(
            pat.capture_named(
                "/regions/us-west-2/model/anthropic.claude/converse",
                "region"
            ),
            Some("us-west-2")
        );
        assert_eq!(
            pat.capture_named(
                "/regions/us-west-2/model/anthropic.claude/converse",
                "model"
            ),
            Some("anthropic.claude")
        );
    }

    #[test]
    fn test_capture_named_no_match_returns_none() {
        let pat = LiteralOrRegex::regex("/regions/(?<region>[^/]+)/converse$").expect("valid");
        assert_eq!(pat.capture_named("/v1/chat/completions", "region"), None);
    }

    #[test]
    fn test_capture_named_missing_name_returns_none() {
        let pat = LiteralOrRegex::regex("/regions/(?<region>[^/]+)/converse$").expect("valid");
        assert_eq!(
            pat.capture_named("/regions/us-east-1/converse", "service"),
            None
        );
    }

    #[test]
    fn test_capture_named_literal_returns_none() {
        let pat = LiteralOrRegex::Literal("/v1/chat/completions".into());
        assert_eq!(pat.capture_named("/v1/chat/completions", "region"), None);
    }

    #[test]
    fn test_has_capture_name_true_for_named_group() {
        let pat = LiteralOrRegex::regex("/regions/(?<region>[^/]+)/converse$").expect("valid");
        assert!(pat.has_capture_name("region"));
    }

    #[test]
    fn test_has_capture_name_false_for_other_name() {
        let pat = LiteralOrRegex::regex("/regions/(?<region>[^/]+)/converse$").expect("valid");
        assert!(!pat.has_capture_name("service"));
    }

    #[test]
    fn test_has_capture_name_false_for_unnamed_group_only() {
        let pat = LiteralOrRegex::regex("/regions/([^/]+)/converse$").expect("valid");
        assert!(!pat.has_capture_name("region"));
    }

    #[test]
    fn test_has_capture_name_false_for_literal() {
        let pat = LiteralOrRegex::Literal("/v1/chat/completions".into());
        assert!(!pat.has_capture_name("region"));
    }
}
