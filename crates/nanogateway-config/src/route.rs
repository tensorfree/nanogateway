use crate::literal_or_regex::LiteralOrRegex;
use http::Method;
use serde::Deserialize;
use serde::de;
use serde_untagged::UntaggedEnumVisitor;
use std::fmt;

/// A route pattern with an optional HTTP method constraint.
///
/// Deserializes from either:
/// - A bare string `"/v1/messages"` or `"regex::^/v1/.*"` — `method` is `None`
///   (matches any method); `path` parses with the same literal-or-`regex::…`
///   semantics as [`LiteralOrRegex`].
/// - A table `{ method = "POST", path = "/v1/messages" }` — `method` parses
///   case-insensitively into [`http::Method`]; `path` parses identically to
///   the bare-string form. The `method` key is optional; omitting it is
///   equivalent to the bare-string form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub method: Option<Method>,
    pub path: LiteralOrRegex,
}

impl Route {
    /// Convenience constructor for a path-only route (method=None).
    pub fn path_only(path: LiteralOrRegex) -> Self {
        Self { method: None, path }
    }

    /// Returns the inner path pattern.
    pub fn path(&self) -> &LiteralOrRegex {
        &self.path
    }

    /// Returns `true` if this route matches the given request method+path.
    /// A `None` method on the route matches any request method.
    pub fn matches(&self, request_method: &Method, value: &str) -> bool {
        let Route { method, path } = self;
        if let Some(m) = method
            && m != request_method
        {
            return false;
        }
        path.matches(value)
    }

    /// Delegating accessor: see [`LiteralOrRegex::capture`].
    pub fn capture<'a>(&self, value: &'a str) -> Option<&'a str> {
        self.path.capture(value)
    }

    /// Delegating accessor: see [`LiteralOrRegex::capture_named`].
    pub fn capture_named<'a>(&self, value: &'a str, name: &str) -> Option<&'a str> {
        self.path.capture_named(value, name)
    }

    /// Delegating accessor: see [`LiteralOrRegex::has_capture_name`].
    pub fn has_capture_name(&self, name: &str) -> bool {
        self.path.has_capture_name(name)
    }
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.method {
            Some(m) => write!(f, "{m} {}", self.path),
            None => write!(f, "{}", self.path),
        }
    }
}

fn parse_method<E: de::Error>(s: &str) -> Result<Method, E> {
    let upper = s.to_ascii_uppercase();
    Method::from_bytes(upper.as_bytes())
        .map_err(|_| de::Error::custom(format!("invalid HTTP method: `{s}`")))
}

fn parse_path<E: de::Error>(s: &str) -> Result<LiteralOrRegex, E> {
    LiteralOrRegex::parse(s).map_err(de::Error::custom)
}

/// Wire shape of [`Route`]'s table form. `#[serde(deny_unknown_fields)]`
/// makes typos like `methed = "POST"` fail at config-load time. Used only
/// inside the [`Deserialize`] impl below.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteObject {
    #[serde(default)]
    method: Option<String>,
    path: String,
}

impl<'de> Deserialize<'de> for Route {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        UntaggedEnumVisitor::new()
            .expecting(
                "a path string (e.g. \"/v1/foo\" or \"regex::/v1/.*\") or a table \
                 `{ method = \"POST\", path = \"/v1/foo\" }`",
            )
            .string(|s| {
                Ok(Route {
                    method: None,
                    path: parse_path(s)?,
                })
            })
            .map(|m| {
                let RouteObject { method, path } = m.deserialize::<RouteObject>()?;
                Ok(Route {
                    method: method.as_deref().map(parse_method).transpose()?,
                    path: parse_path(&path)?,
                })
            })
            .deserialize(deserializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Wrapper {
        route: Route,
    }

    fn parse(toml_str: &str) -> Route {
        toml::from_str::<Wrapper>(toml_str)
            .expect("deserialize")
            .route
    }

    #[test]
    fn deserialize_bare_string_literal() {
        let r = parse(r#"route = "/v1/foo""#);
        assert_eq!(r.method, None);
        assert_eq!(r.path, LiteralOrRegex::Literal("/v1/foo".into()));
    }

    #[test]
    fn deserialize_bare_string_regex() {
        let r = parse(r#"route = "regex::/v1/.*""#);
        assert_eq!(r.method, None);
        assert_eq!(
            r.path,
            LiteralOrRegex::regex("/v1/.*").expect("valid regex")
        );
    }

    #[test]
    fn deserialize_object_method_and_path() {
        let r = parse(r#"route = { method = "POST", path = "/v1/foo" }"#);
        assert_eq!(r.method, Some(Method::POST));
        assert_eq!(r.path, LiteralOrRegex::Literal("/v1/foo".into()));
    }

    #[test]
    fn deserialize_object_path_only() {
        // Per design: missing `method` key matches any method, identical to
        // the bare-string form.
        let r = parse(r#"route = { path = "/v1/foo" }"#);
        assert_eq!(r.method, None);
        assert_eq!(r.path, LiteralOrRegex::Literal("/v1/foo".into()));
    }

    #[test]
    fn deserialize_object_regex_path() {
        let r = parse(r#"route = { method = "GET", path = "regex::^/v1/.*" }"#);
        assert_eq!(r.method, Some(Method::GET));
        assert_eq!(
            r.path,
            LiteralOrRegex::regex("^/v1/.*").expect("valid regex")
        );
    }

    #[test]
    fn deserialize_method_case_insensitive() {
        let lower = parse(r#"route = { method = "get", path = "/x" }"#);
        let mixed = parse(r#"route = { method = "Post", path = "/x" }"#);
        let upper = parse(r#"route = { method = "PATCH", path = "/x" }"#);
        assert_eq!(lower.method, Some(Method::GET));
        assert_eq!(mixed.method, Some(Method::POST));
        assert_eq!(upper.method, Some(Method::PATCH));
    }

    #[test]
    fn deserialize_extension_method_accepted() {
        // `http::Method::from_bytes` accepts any valid HTTP token.
        let r = parse(r#"route = { method = "QUERY", path = "/x" }"#);
        assert_eq!(r.method.as_ref().map(|m| m.as_str()), Some("QUERY"));
    }

    #[test]
    fn deserialize_invalid_method_fails() {
        // Space is not a valid HTTP token character.
        let r = toml::from_str::<Wrapper>(r#"route = { method = "INVA LID", path = "/x" }"#);
        assert!(r.is_err(), "expected error for invalid method, got {r:?}");
    }

    #[test]
    fn deserialize_invalid_regex_path_fails() {
        let r = toml::from_str::<Wrapper>(r#"route = { method = "POST", path = "regex::[" }"#);
        assert!(r.is_err(), "expected error for invalid regex, got {r:?}");
    }

    #[test]
    fn deserialize_bare_string_invalid_regex_fails() {
        let r = toml::from_str::<Wrapper>(r#"route = "regex::[invalid""#);
        assert!(r.is_err(), "expected error for invalid regex");
    }

    #[test]
    fn deserialize_unknown_key_fails() {
        let r = toml::from_str::<Wrapper>(r#"route = { methed = "POST", path = "/x" }"#);
        assert!(r.is_err(), "expected error for unknown key, got {r:?}");
    }

    #[test]
    fn deserialize_missing_path_fails() {
        let r = toml::from_str::<Wrapper>(r#"route = { method = "POST" }"#);
        assert!(r.is_err(), "expected error for missing path, got {r:?}");
    }

    // --- matches ---

    #[test]
    fn matches_no_method_constraint_matches_any() {
        let r = Route::path_only(LiteralOrRegex::Literal("/x".into()));
        assert!(r.matches(&Method::GET, "/x"));
        assert!(r.matches(&Method::POST, "/x"));
        assert!(r.matches(&Method::DELETE, "/x"));
    }

    #[test]
    fn matches_method_constraint_only_that_method() {
        let r = Route {
            method: Some(Method::POST),
            path: LiteralOrRegex::Literal("/x".into()),
        };
        assert!(r.matches(&Method::POST, "/x"));
        assert!(!r.matches(&Method::GET, "/x"));
        assert!(!r.matches(&Method::POST, "/y"));
    }

    #[test]
    fn matches_regex_path_with_method() {
        let r = Route {
            method: Some(Method::GET),
            path: LiteralOrRegex::regex("^/v1/.*").expect("valid"),
        };
        assert!(r.matches(&Method::GET, "/v1/foo"));
        assert!(!r.matches(&Method::POST, "/v1/foo"));
        assert!(!r.matches(&Method::GET, "/v2/foo"));
    }

    // --- display ---

    #[test]
    fn display_path_only() {
        let r = Route::path_only(LiteralOrRegex::Literal("/v1/x".into()));
        assert_eq!(r.to_string(), "/v1/x");
    }

    #[test]
    fn display_method_and_path() {
        let r = Route {
            method: Some(Method::POST),
            path: LiteralOrRegex::Literal("/v1/x".into()),
        };
        assert_eq!(r.to_string(), "POST /v1/x");
    }
}
