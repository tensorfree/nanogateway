//! Provider-specific usage extractors.
//!
//! Each provider returns a `usage` block in a slightly different shape.
//! We try each known shape against the JSON body; the first that yields
//! a non-empty token count wins. Unknown shapes fall through and the
//! plugin logs a warning, skipping cost compute for that request.

use serde::Deserialize;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParsedUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens served from cache (Anthropic `cache_read_input_tokens`,
    /// OpenAI `prompt_tokens_details.cached_tokens`). Subtracted from
    /// `input_tokens` before multiplying by the input rate, then
    /// multiplied by the cached-input rate. Operators see one cost.
    pub cached_input_tokens: u64,
    /// Anthropic-only: tokens used to *create* a cache entry. Usually
    /// charged at a premium. Zero for everyone else.
    pub cache_creation_input_tokens: u64,
    /// Best-effort model name from the response body. Falls back to
    /// the request body's `model` field if the response doesn't echo it.
    pub model: Option<String>,
}

impl ParsedUsage {
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0 && self.cached_input_tokens == 0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UsageParseError {
    #[error("response body is not valid JSON: {0}")]
    NotJson(#[source] serde_json::Error),
    #[error("response body has no recognised usage block (tried OpenAI, Anthropic shapes)")]
    NoUsage,
}

pub fn parse_usage(body: &[u8]) -> Result<ParsedUsage, UsageParseError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(UsageParseError::NotJson)?;

    // Try OpenAI shape first (chat completions, responses): `usage.prompt_tokens`.
    if let Some(usage) = parse_openai(&value) {
        return Ok(usage);
    }
    // Then Anthropic shape: `usage.input_tokens`.
    if let Some(usage) = parse_anthropic(&value) {
        return Ok(usage);
    }
    // Then GCP Vertex / Gemini: `usageMetadata.promptTokenCount`.
    if let Some(usage) = parse_google(&value) {
        return Ok(usage);
    }
    Err(UsageParseError::NoUsage)
}

#[derive(Debug, Deserialize)]
struct OpenAiTop {
    usage: Option<OpenAiUsage>,
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<OpenAiDetails>,
}

#[derive(Debug, Deserialize)]
struct OpenAiDetails {
    cached_tokens: Option<u64>,
}

fn parse_openai(v: &serde_json::Value) -> Option<ParsedUsage> {
    let top: OpenAiTop = serde_json::from_value(v.clone()).ok()?;
    let usage = top.usage?;
    let input = usage.prompt_tokens.unwrap_or(0);
    let output = usage.completion_tokens.unwrap_or(0);
    let cached = usage
        .prompt_tokens_details
        .and_then(|d| d.cached_tokens)
        .unwrap_or(0);
    if input == 0 && output == 0 && cached == 0 {
        return None;
    }
    Some(ParsedUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cache_creation_input_tokens: 0,
        model: top.model,
    })
}

#[derive(Debug, Deserialize)]
struct AnthropicTop {
    usage: Option<AnthropicUsage>,
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

fn parse_anthropic(v: &serde_json::Value) -> Option<ParsedUsage> {
    let top: AnthropicTop = serde_json::from_value(v.clone()).ok()?;
    let usage = top.usage?;
    let input = usage.input_tokens.unwrap_or(0);
    let output = usage.output_tokens.unwrap_or(0);
    let cached = usage.cache_read_input_tokens.unwrap_or(0);
    let create = usage.cache_creation_input_tokens.unwrap_or(0);
    if input == 0 && output == 0 && cached == 0 && create == 0 {
        return None;
    }
    Some(ParsedUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cache_creation_input_tokens: create,
        model: top.model,
    })
}

#[derive(Debug, Deserialize)]
struct GoogleTop {
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<GoogleUsage>,
    #[serde(rename = "modelVersion")]
    model_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleUsage {
    #[serde(rename = "promptTokenCount")]
    prompt_token_count: Option<u64>,
    #[serde(rename = "candidatesTokenCount")]
    candidates_token_count: Option<u64>,
    #[serde(rename = "cachedContentTokenCount")]
    cached_content_token_count: Option<u64>,
}

fn parse_google(v: &serde_json::Value) -> Option<ParsedUsage> {
    let top: GoogleTop = serde_json::from_value(v.clone()).ok()?;
    let usage = top.usage_metadata?;
    let input = usage.prompt_token_count.unwrap_or(0);
    let output = usage.candidates_token_count.unwrap_or(0);
    let cached = usage.cached_content_token_count.unwrap_or(0);
    if input == 0 && output == 0 && cached == 0 {
        return None;
    }
    Some(ParsedUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cache_creation_input_tokens: 0,
        model: top.model_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_chat_completion() {
        let body = br#"{
            "id": "chatcmpl-001",
            "object": "chat.completion",
            "model": "gpt-4-turbo-2024",
            "choices": [],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "total_tokens": 150,
                "prompt_tokens_details": { "cached_tokens": 20 }
            }
        }"#;
        let u = parse_usage(body).unwrap();
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.output_tokens, 50);
        assert_eq!(u.cached_input_tokens, 20);
        assert_eq!(u.model.as_deref(), Some("gpt-4-turbo-2024"));
    }

    #[test]
    fn parses_anthropic_messages() {
        let body = br#"{
            "id": "msg_01",
            "type": "message",
            "model": "claude-opus-4-20250101",
            "content": [],
            "usage": {
                "input_tokens": 100,
                "output_tokens": 50,
                "cache_read_input_tokens": 20,
                "cache_creation_input_tokens": 0
            }
        }"#;
        let u = parse_usage(body).unwrap();
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.output_tokens, 50);
        assert_eq!(u.cached_input_tokens, 20);
        assert_eq!(u.model.as_deref(), Some("claude-opus-4-20250101"));
    }

    #[test]
    fn parses_google_generate_content() {
        let body = br#"{
            "candidates": [],
            "modelVersion": "gemini-2.0-flash",
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 50,
                "totalTokenCount": 150
            }
        }"#;
        let u = parse_usage(body).unwrap();
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.output_tokens, 50);
        assert_eq!(u.model.as_deref(), Some("gemini-2.0-flash"));
    }

    #[test]
    fn fails_on_non_json() {
        let body = b"hello world";
        assert!(matches!(
            parse_usage(body),
            Err(UsageParseError::NotJson(_))
        ));
    }

    #[test]
    fn fails_on_no_usage_block() {
        let body = br#"{"id":"x","model":"y"}"#;
        assert!(matches!(parse_usage(body), Err(UsageParseError::NoUsage)));
    }
}
