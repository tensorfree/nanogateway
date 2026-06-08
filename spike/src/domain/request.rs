//! Request — the raw inbound HTTP request, the gateway's ingress fact.
//!
//! This is what a passthrough reverse proxy reads: method, path, headers. It is
//! NOT the call's *semantics* (no model, no messages — that's the Wire Format
//! bridge a passthrough never crosses). Just enough to resolve the provider
//! from the path and check the request is forwardable.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::names::RoutePath;

/// HTTP method. A small typed set — not a naked string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
}

impl Method {
    /// The HTTP method token — a **stable** string (vs `Debug`, which isn't a
    /// serialization contract). Policy CEL keys on this (`request.method`), so it
    /// must not drift if the enum's derived `Debug` changes.
    pub fn as_str(&self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Head => "HEAD",
            Method::Options => "OPTIONS",
        }
    }
}

/// A header name. Stored lower-cased — HTTP header names are case-insensitive,
/// so we normalize once and compare without surprises.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HeaderName(String);

impl HeaderName {
    pub fn new(s: impl AsRef<str>) -> Self {
        Self(s.as_ref().to_ascii_lowercase())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A header value (opaque to a passthrough — we never inspect its contents,
/// only presence).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderValue(pub String);

/// The inbound request's (or upstream response's) headers. A **multimap** —
/// HTTP allows a header to repeat (`Set-Cookie`, `Via`, appended `X-Forwarded-For`),
/// so a faithful relay must not collapse repeats to last-write-wins.
#[derive(Debug, Clone, Default)]
pub struct Headers(BTreeMap<HeaderName, Vec<HeaderValue>>);

impl Headers {
    /// The FIRST value for a name (the single-value view callers like auth/CEL want).
    pub fn get(&self, name: &str) -> Option<&HeaderValue> {
        self.0.get(&HeaderName::new(name)).and_then(|vs| vs.first())
    }

    /// Replace any existing values for `name` with a single `value`. Used by the
    /// credentials plane to inject the gateway's upstream key.
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.0.insert(HeaderName::new(name), vec![HeaderValue(value.into())]);
    }

    /// Remove all values for `name`. Used to STRIP the caller's inbound gateway
    /// credential before forwarding, so it never leaks upstream.
    pub fn remove(&mut self, name: &str) {
        self.0.remove(&HeaderName::new(name));
    }

    /// Iterate (name, value) as plain `&str`, **one pair per value** — a repeated
    /// header yields multiple pairs, so relaying preserves every value. For
    /// relaying without leaking the typed wrappers across the seam.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .flat_map(|(k, vs)| vs.iter().map(move |v| (k.0.as_str(), v.0.as_str())))
    }

}

impl<S: AsRef<str>, V: AsRef<str>> FromIterator<(S, V)> for Headers {
    fn from_iter<I: IntoIterator<Item = (S, V)>>(iter: I) -> Self {
        let mut map: BTreeMap<HeaderName, Vec<HeaderValue>> = BTreeMap::new();
        for (k, v) in iter {
            map.entry(HeaderName::new(k)).or_default().push(HeaderValue(v.as_ref().to_string()));
        }
        Headers(map)
    }
}

/// A header value authored as either a scalar (`x-api-key: sk-…`) or an array
/// (`set-cookie: [a, b]`) — both normalize to the multimap's value list.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl<'de> Deserialize<'de> for Headers {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // A map of name → (value | [values]) — scalar for hand-authored YAML,
        // array for a persisted cassette round-trip. Both flatten to the multimap.
        let raw = BTreeMap::<String, OneOrMany>::deserialize(d)?;
        let mut map: BTreeMap<HeaderName, Vec<HeaderValue>> = BTreeMap::new();
        for (k, v) in raw {
            let values = match v {
                OneOrMany::One(s) => vec![HeaderValue(s)],
                OneOrMany::Many(vs) => vs.into_iter().map(HeaderValue).collect(),
            };
            map.entry(HeaderName::new(k)).or_default().extend(values);
        }
        Ok(Headers(map))
    }
}

impl Serialize for Headers {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // name → [values] (array even for one value) so multi-value headers
        // round-trip through a cassette losslessly.
        s.collect_map(
            self.0
                .iter()
                .map(|(k, vs)| (k.0.as_str(), vs.iter().map(|v| v.0.as_str()).collect::<Vec<_>>())),
        )
    }
}

/// Raw body bytes — opaque on the wire. A passthrough relays them untouched;
/// only a Wire-Format bridge ever parses them. The response side reuses this
/// (re-exported as `forward::Body`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Body(pub Vec<u8>);

impl Body {
    pub fn text(s: impl AsRef<str>) -> Self {
        Body(s.as_ref().as_bytes().to_vec())
    }
    pub fn as_str(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }
}

/// The raw inbound request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub path: RoutePath,
    /// The raw query string (without the `?`), if any. Preserved verbatim and
    /// relayed to the upstream — routing matches on `path` alone, but a faithful
    /// relay must not drop `?api-version=…` and friends.
    pub query: Option<String>,
    pub headers: Headers,
    /// Raw request body (the JSON a real LLM call carries). Empty for the
    /// route/credential checks a passthrough makes; needed to relay for real.
    pub body: Body,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_preserve_repeats() {
        // A repeated header keeps BOTH values (relay fidelity); `get` is the
        // first-value single view; `iter` yields every value.
        let h = Headers::from_iter([("set-cookie", "a"), ("x", "1"), ("set-cookie", "b")]);
        assert_eq!(h.get("set-cookie").unwrap().0, "a", "get() = first value");
        let cookies: Vec<&str> =
            h.iter().filter(|(k, _)| *k == "set-cookie").map(|(_, v)| v).collect();
        assert_eq!(cookies, vec!["a", "b"], "both repeated values survive iter()");
    }

    #[test]
    fn headers_roundtrip_scalar_and_array() {
        // Scalar-authored (YAML) and array-authored (cassette) both parse; a
        // multi-value header round-trips through serialize→deserialize.
        let scalar: Headers = serde_yaml::from_str("x-api-key: sk-1").unwrap();
        assert_eq!(scalar.get("x-api-key").unwrap().0, "sk-1");
        let multi = Headers::from_iter([("set-cookie", "a"), ("set-cookie", "b")]);
        let json = serde_json::to_string(&multi).unwrap();
        let back: Headers = serde_json::from_str(&json).unwrap();
        let cookies: Vec<&str> = back.iter().map(|(_, v)| v).collect();
        assert_eq!(cookies, vec!["a", "b"], "multi-value survives a cassette round-trip");
    }
}
