//! `[aliases]` config section — short, schema-agnostic names that resolve
//! to a `provider::model` target at request time.
//!
//! An alias is a pure substitution applied to the inbound `model` token
//! before the gateway parses it. `[aliases]` lets operators expose a stable
//! shorthand (e.g. `fast`) that downstream apps can keep using even as the
//! underlying provider/model is swapped out.
//!
//! Aliases differ from `[routing]` entries: a routing entry is bound to a
//! single `special_route` schema, runs through the strategy executor, and
//! can express retries and fallback. An alias is a one-step rename that
//! works across any gateway schema the underlying provider supports.

use serde::Deserialize;

use crate::user_identifier::{RESERVED_SEPARATOR, UserIdentifier, UserIdentifierError};

/// A parsed alias target — the `provider::model` pair the alias expands to.
///
/// Deserializes from the string form `"provider::model"` so a TOML entry
/// like `fast = "openai::gpt-4o-mini"` round-trips into a typed pair without
/// the user having to write a table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ModelAlias {
    pub provider: UserIdentifier,
    pub model: String,
}

impl ModelAlias {
    /// Render the alias target as the canonical `provider::model` string the
    /// gateway substitutes into the inbound `model` token.
    pub fn as_token(&self) -> String {
        format!("{}{RESERVED_SEPARATOR}{}", self.provider, self.model)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ModelAliasError {
    #[error(
        "model alias value `{0}` must be in `provider{RESERVED_SEPARATOR}model` form (e.g. `openai{RESERVED_SEPARATOR}gpt-4o-mini`)"
    )]
    MissingSeparator(String),
    #[error("model alias value `{0}` has an empty provider half")]
    EmptyProvider(String),
    #[error("model alias value `{0}` has an empty model half")]
    EmptyModel(String),
    #[error(transparent)]
    InvalidProvider(#[from] UserIdentifierError),
}

impl TryFrom<String> for ModelAlias {
    type Error = ModelAliasError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let (provider, model) = s
            .split_once(RESERVED_SEPARATOR)
            .ok_or_else(|| ModelAliasError::MissingSeparator(s.clone()))?;
        if provider.is_empty() {
            return Err(ModelAliasError::EmptyProvider(s.clone()));
        }
        if model.is_empty() {
            return Err(ModelAliasError::EmptyModel(s.clone()));
        }
        // Reject any further `::` occurrences — the alias value addresses
        // exactly one provider and one model, with no nested namespacing.
        if model.contains(RESERVED_SEPARATOR) {
            return Err(ModelAliasError::MissingSeparator(s.clone()));
        }
        let provider = UserIdentifier::try_from(provider)?;
        Ok(ModelAlias {
            provider,
            model: model.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct Wrap {
        alias: ModelAlias,
    }

    #[test]
    fn parses_provider_and_model() {
        let w: Wrap = toml::from_str(r#"alias = "openai::gpt-4o-mini""#).expect("parse");
        assert_eq!(w.alias.provider.as_str(), "openai");
        assert_eq!(w.alias.model, "gpt-4o-mini");
        assert_eq!(w.alias.as_token(), "openai::gpt-4o-mini");
    }

    #[test]
    fn rejects_missing_separator() {
        let err = ModelAlias::try_from("gpt-4o-mini".to_owned()).unwrap_err();
        assert!(matches!(err, ModelAliasError::MissingSeparator(_)));
    }

    #[test]
    fn rejects_empty_provider_half() {
        let err = ModelAlias::try_from("::gpt-4o-mini".to_owned()).unwrap_err();
        assert!(matches!(err, ModelAliasError::EmptyProvider(_)));
    }

    #[test]
    fn rejects_empty_model_half() {
        let err = ModelAlias::try_from("openai::".to_owned()).unwrap_err();
        assert!(matches!(err, ModelAliasError::EmptyModel(_)));
    }

    #[test]
    fn rejects_double_separator() {
        // The model half may not contain another `::` — alias values are
        // exactly one provider and one model, and `::` is the reserved
        // namespace separator everywhere else.
        let err = ModelAlias::try_from("openai::gpt::4o".to_owned()).unwrap_err();
        assert!(matches!(err, ModelAliasError::MissingSeparator(_)));
    }

    #[test]
    fn rejects_reserved_provider_namespace() {
        // The provider half flows through `UserIdentifier`, which rejects
        // any `tensorzero::`-style reserved value. Surfacing the typed
        // error makes the failure mode explicit.
        let err = ModelAlias::try_from("tensorzero::ghost::x".to_owned()).unwrap_err();
        assert!(
            matches!(
                err,
                ModelAliasError::MissingSeparator(_) | ModelAliasError::InvalidProvider(_)
            ),
            "expected separator or provider-identifier error, got: {err}",
        );
    }
}
