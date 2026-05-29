//! Request — the raw inbound HTTP request, the gateway's ingress fact.
//!
//! This is what a passthrough reverse proxy reads: method, path, headers. It is
//! NOT the call's *semantics* (no model, no messages — that's the Wire Format
//! bridge a passthrough never crosses). Just enough to resolve the provider
//! from the path and check the request is forwardable.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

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

/// The inbound request's headers.
#[derive(Debug, Clone, Default)]
pub struct Headers(BTreeMap<HeaderName, HeaderValue>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&HeaderValue> {
        self.0.get(&HeaderName::new(name))
    }

    /// Iterate (name, value) as plain `&str` — for relaying to a real client
    /// without leaking the typed wrappers across the seam.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.0.as_str(), v.0.as_str()))
    }

    /// Does the request carry an upstream credential? A passthrough forwards the
    /// caller's OWN key, so "no key" means "nothing to forward with" → 401.
    /// (Later chapters replace this with real auth; here it's mere presence.)
    pub fn has_api_key(&self) -> bool {
        self.get("x-api-key").is_some() || self.get("authorization").is_some()
    }
}

impl<S: AsRef<str>, V: AsRef<str>> FromIterator<(S, V)> for Headers {
    fn from_iter<I: IntoIterator<Item = (S, V)>>(iter: I) -> Self {
        Headers(
            iter.into_iter()
                .map(|(k, v)| (HeaderName::new(k), HeaderValue(v.as_ref().to_string())))
                .collect(),
        )
    }
}

impl<'de> Deserialize<'de> for Headers {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // A YAML map of name → value, normalized into typed headers.
        Ok(Headers::from_iter(BTreeMap::<String, String>::deserialize(d)?))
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
    pub headers: Headers,
    /// Raw request body (the JSON a real LLM call carries). Empty for the
    /// route/credential checks a passthrough makes; needed to relay for real.
    pub body: Body,
}
