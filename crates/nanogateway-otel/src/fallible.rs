//! Per-field success-or-error wrapper for parser mirror types.
//!
//! `Fallible<T>` captures a single field's parse outcome — either a typed
//! value or a string-form deserialization error — without aborting the
//! enclosing struct. A field whose JSON value doesn't match the expected
//! type lands as `Fallible::Err(msg)`; sibling fields keep parsing.
//!
//! The custom [`Deserialize`] impl deserializes the incoming data into a
//! `serde_json::Value` first, then attempts a second-pass deserialize into
//! `T`. A failure on the second pass is converted into `Fallible::Err`
//! rather than propagated up — that's the whole point of the type.
//!
//! `Default` for `Fallible<T>` is `Fallible::Ok(T::default())`. Combined
//! with `#[serde(default)]` on the enclosing struct, missing fields land
//! as `Fallible::Ok(default)` (or `None` for `Option<Fallible<T>>`).

use crate::loose::{ParseError, ParseErrorKind};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

/// A field that either parsed successfully or failed with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallible<T> {
    Ok(T),
    Err(String),
}

impl<T: Default> Default for Fallible<T> {
    fn default() -> Self {
        Self::Ok(T::default())
    }
}

impl<T> Fallible<T> {
    /// `Some(&T)` if `Ok`, `None` if `Err`. Read-only access without
    /// touching the error string.
    pub fn as_ok(&self) -> Option<&T> {
        match self {
            Self::Ok(v) => Some(v),
            Self::Err(_) => None,
        }
    }

    /// `Some(&str)` if `Err`, `None` if `Ok`.
    pub fn as_err(&self) -> Option<&str> {
        match self {
            Self::Err(e) => Some(e.as_str()),
            Self::Ok(_) => None,
        }
    }

    /// Consume into `Option<T>`, discarding any error.
    pub fn into_ok(self) -> Option<T> {
        match self {
            Self::Ok(v) => Some(v),
            Self::Err(_) => None,
        }
    }

    /// Consume into `Option<T>`, recording any error onto `errors` as a
    /// [`ParseErrorKind::UnexpectedShape`] tagged with `field`. Use this
    /// at conversion call-sites that would otherwise silently drop the
    /// failure (`if let Some(Fallible::Ok(x)) = ...` or
    /// `.and_then(Fallible::into_ok)`) — the error then surfaces on the
    /// `nanogateway.otel.{request,response}_parse_errors` span attribute
    /// instead of disappearing.
    pub fn into_ok_or_record(self, field: &'static str, errors: &mut Vec<ParseError>) -> Option<T> {
        match self {
            Self::Ok(v) => Some(v),
            Self::Err(e) => {
                errors.push(ParseError::with_context(
                    ParseErrorKind::UnexpectedShape { field: Some(field) },
                    e,
                ));
                None
            }
        }
    }

    /// Map the inner value, preserving any error.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Fallible<U> {
        match self {
            Self::Ok(v) => Fallible::Ok(f(v)),
            Self::Err(e) => Fallible::Err(e),
        }
    }

    /// Chain a fallible operation on `&T`. If `self` is `Ok` and `f`
    /// succeeds, returns `Fallible::Ok(u)`; if `f` fails, the error is
    /// stringified into `Fallible::Err`. Existing errors are preserved
    /// (cloned). Use this to convert e.g. `Fallible<Vec<T>>` into
    /// `Fallible<String>` via `serde_json::to_string`.
    pub fn and_then<U, E>(&self, f: impl FnOnce(&T) -> Result<U, E>) -> Fallible<U>
    where
        E: core::fmt::Display,
    {
        match self {
            Self::Ok(v) => match f(v) {
                Ok(u) => Fallible::Ok(u),
                Err(e) => Fallible::Err(e.to_string()),
            },
            Self::Err(e) => Fallible::Err(e.clone()),
        }
    }
}

impl<T: Default> Fallible<T> {
    /// Return `T` on `Ok`, the type's default on `Err`. Useful when the
    /// caller doesn't need the error string — it stays attached to the
    /// original `Fallible` if propagated, or is dropped here.
    pub fn unwrap_or_default(self) -> T {
        match self {
            Self::Ok(v) => v,
            Self::Err(_) => T::default(),
        }
    }
}

/// Helpers for `Option<Fallible<T>>` — the most common shape in
/// [`crate::parts`] and the wire mirrors. Lets call sites peek through
/// both layers without writing `.as_ref().and_then(Fallible::as_ok)`.
pub trait OptFallibleExt<T> {
    /// `Some(&T)` if present and `Ok`; `None` otherwise.
    fn as_ok_value(&self) -> Option<&T>;
    /// `Some(&str)` if present and `Err`; `None` otherwise.
    fn as_err_msg(&self) -> Option<&str>;
    /// Two-layer flatten of [`Fallible::into_ok_or_record`]: `None` stays
    /// `None` (no error to record), `Some(Fallible::Ok(v))` returns
    /// `Some(v)`, and `Some(Fallible::Err(e))` pushes onto `errors` and
    /// returns `None`.
    fn into_ok_or_record(self, field: &'static str, errors: &mut Vec<ParseError>) -> Option<T>;
}

impl<T> OptFallibleExt<T> for Option<Fallible<T>> {
    fn as_ok_value(&self) -> Option<&T> {
        self.as_ref().and_then(Fallible::as_ok)
    }
    fn as_err_msg(&self) -> Option<&str> {
        self.as_ref().and_then(Fallible::as_err)
    }
    fn into_ok_or_record(self, field: &'static str, errors: &mut Vec<ParseError>) -> Option<T> {
        self?.into_ok_or_record(field, errors)
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Fallible<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // We need to deserialize to an intermediate `Value` so that
        // a parent stream deserialization (e.g. `Vec<Fallible<T>>`)
        // can continue past the failed field.
        // It should always be possible to deserialize into a `Value`,
        // so we propagate the error if it fails
        // We only capture deserialization errors for the underlying type `T`
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match serde_json::from_value::<T>(value) {
            Ok(v) => Self::Ok(v),
            Err(e) => Self::Err(e.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default)]
    struct Holder {
        a: Option<Fallible<i64>>,
        b: Fallible<String>,
        c: Option<Fallible<Vec<i64>>>,
    }

    #[test]
    fn ok_path_round_trips() {
        let h: Holder = serde_json::from_str(r#"{"a":7,"b":"hi","c":[1,2,3]}"#).unwrap();
        assert_eq!(h.a, Some(Fallible::Ok(7)));
        assert_eq!(h.b, Fallible::Ok("hi".to_owned()));
        assert_eq!(h.c, Some(Fallible::Ok(vec![1, 2, 3])));
    }

    #[test]
    fn type_mismatch_lands_as_err_not_struct_failure() {
        let h: Holder = serde_json::from_str(r#"{"a":"nope","b":42,"c":"oops"}"#).unwrap();
        assert!(matches!(h.a, Some(Fallible::Err(_))));
        assert!(matches!(h.b, Fallible::Err(_)));
        assert!(matches!(h.c, Some(Fallible::Err(_))));
    }

    #[test]
    fn one_bad_field_does_not_taint_siblings() {
        let h: Holder = serde_json::from_str(r#"{"a":7,"b":42,"c":[1,2]}"#).unwrap();
        assert_eq!(h.a, Some(Fallible::Ok(7)));
        assert!(matches!(h.b, Fallible::Err(_)));
        assert_eq!(h.c, Some(Fallible::Ok(vec![1, 2])));
    }

    #[test]
    fn vec_partial_failure_leaves_stream_clean_for_sibling() {
        // Regression guard for the streaming-deserializer hazard: if
        // `Fallible::deserialize` were a thin `T::deserialize` wrapper,
        // `Vec<i64>` parsing `[1, "bad", 3]` would consume `[`, `1`, `,`,
        // and the string `"bad"`, then error mid-array. The parent struct's
        // `MapAccess` would then trip on the leftover `, 3 ]` and never
        // reach `sentinel`, so the whole struct parse would fail.
        //
        // The two-pass `Value`/`from_value` design captures the entire
        // array as a `Value` (which accepts any shape) before attempting
        // the typed coercion, so the parser stream is correctly positioned
        // at the next field and `sentinel` parses normally.
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct StreamingHolder {
            items: Fallible<Vec<i64>>,
            sentinel: i64,
        }

        let h: StreamingHolder =
            serde_json::from_str(r#"{"items":[1,"bad",3],"sentinel":99}"#).unwrap();
        assert!(matches!(h.items, Fallible::Err(_)), "items: {:?}", h.items);
        assert_eq!(h.sentinel, 99);
    }

    #[test]
    fn missing_optional_field_is_none() {
        let h: Holder = serde_json::from_str("{}").unwrap();
        assert!(h.a.is_none());
        assert_eq!(h.b, Fallible::Ok(String::new()));
        assert!(h.c.is_none());
    }

    #[test]
    fn null_in_optional_is_none() {
        // serde's standard Option behavior: null → None, before our
        // Fallible deserializer is even called.
        let h: Holder = serde_json::from_str(r#"{"a":null,"c":null}"#).unwrap();
        assert!(h.a.is_none());
        assert!(h.c.is_none());
    }

    #[test]
    fn helpers_extract_value_or_error() {
        let ok: Fallible<i64> = Fallible::Ok(42);
        assert_eq!(ok.as_ok(), Some(&42));
        assert_eq!(ok.as_err(), None);

        let err: Fallible<i64> = Fallible::Err("bad".to_owned());
        assert_eq!(err.as_ok(), None);
        assert_eq!(err.as_err(), Some("bad"));
        assert_eq!(err.unwrap_or_default(), 0);
    }

    #[test]
    fn map_preserves_error() {
        let ok = Fallible::Ok(3i64).map(|v| v * 2);
        assert_eq!(ok, Fallible::Ok(6));
        let err: Fallible<i64> = Fallible::Err("oops".into());
        let mapped = err.map(|v| v * 2);
        assert_eq!(mapped, Fallible::Err("oops".into()));
    }

    #[test]
    fn and_then_chains_fallible_ops() {
        // Ok + success => Ok.
        let ok = Fallible::Ok(vec![1, 2, 3]);
        let serialized = ok.and_then(serde_json::to_string);
        assert_eq!(serialized, Fallible::Ok("[1,2,3]".to_owned()));

        // Ok + failure => Err with the error stringified.
        let ok = Fallible::Ok(0i64);
        let always_fails = ok.and_then(|_| Err::<String, _>("nope"));
        assert_eq!(always_fails, Fallible::Err("nope".to_owned()));

        // Err is preserved through the chain.
        let err: Fallible<Vec<i64>> = Fallible::Err("bad".to_owned());
        let serialized = err.and_then(serde_json::to_string);
        assert_eq!(serialized, Fallible::Err("bad".to_owned()));
    }
}
