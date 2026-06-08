use crate::Target;
use serde::Deserialize;

/// Metering dimension that a rate-limit bucket counts in. Each [`Resource`]
/// is paired with a [`Target`] in config and must be valid for it (e.g.
/// [`Resource::LlmTokens`] only makes sense alongside [`Target::Llm`]).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    /// Counted pre-flight; one ticket consumed per request.
    Requests,
    /// Counted post-flight; debited from response token usage. Only valid
    /// with [`Target::Llm`].
    LlmTokens,
    // Future variants (`McpToolWeight`, `BytesTransferred`, ...) slot in
    // here and add their own (Target, Resource) compatibility rule.
}

impl Resource {
    /// Stable wire / storage-key suffix for this resource. The path segment
    /// (e.g. `inference.providers.openai.tokens_per_minute`) already names the
    /// resource implicitly via the TOML field name, so this suffix exists to
    /// make storage keys self-describing — not to disambiguate within a
    /// Target subtree.
    pub fn as_str(self) -> &'static str {
        match self {
            Resource::Requests => "requests",
            // Stays as `tokens` to match the TOML field-name convention
            // (`tokens_per_minute`). The kind segment in the path
            // (`inference.`) is what differentiates LLM tokens from any future
            // token-shaped metric on a different target.
            Resource::LlmTokens => "tokens",
        }
    }

    /// `true` when this resource is meaningful against `target`. Enforced at
    /// config-load time so an invalid pairing (e.g. `LlmTokens` under a
    /// future non-LLM target) cannot reach the runtime walker.
    pub fn is_valid_for(self, target: &Target) -> bool {
        match self {
            Resource::Requests => true,
            Resource::LlmTokens => matches!(target, Target::Llm { .. }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn llm_target() -> Target {
        Target::Llm {
            provider: "openai".into(),
            model: Some("gpt-5".into()),
        }
    }

    #[test]
    fn requests_is_valid_for_llm() {
        assert!(Resource::Requests.is_valid_for(&llm_target()));
    }

    #[test]
    fn llm_tokens_is_valid_for_llm() {
        assert!(Resource::LlmTokens.is_valid_for(&llm_target()));
    }

    /// `Requests` is universal — every Target variant accepts it. Exercised
    /// here against the `cfg(test)` [`Target::TestStub`] so the universality
    /// stays a tested property, not a comment.
    #[test]
    fn requests_is_valid_for_non_llm_targets() {
        assert!(Resource::Requests.is_valid_for(&Target::TestStub));
    }

    /// The rejection arm the issue calls out: `LlmTokens` must NOT pair
    /// with any non-`Llm` target. Without this assertion, a future
    /// contributor could silently broaden `is_valid_for` and the
    /// validation hook in `nanogateway-config` would stop catching the
    /// mismatch.
    #[test]
    fn llm_tokens_rejected_for_non_llm_target() {
        assert!(
            !Resource::LlmTokens.is_valid_for(&Target::TestStub),
            "LlmTokens must be rejected when paired with a non-Llm target",
        );
    }
}
