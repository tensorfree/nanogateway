//! Wire-level mirror types for Google AI Studio's `generateContent` and
//! `streamGenerateContent` endpoints.
//!
//! ## Reference docs
//!
//! - [`models.generateContent`](https://ai.google.dev/api/generate-content) —
//!   full request / response schemas.
//! - [`Content` / `Part`](https://ai.google.dev/api/caching#Content) —
//!   the polymorphic part shape.
//! - [`GenerationConfig`](https://ai.google.dev/api/generate-content#GenerationConfig).
//! - [`FinishReason`](https://ai.google.dev/api/generate-content#FinishReason).
//! - [`UsageMetadata`](https://ai.google.dev/api/generate-content#UsageMetadata).
//! - [Function calling](https://ai.google.dev/gemini-api/docs/function-calling) —
//!   tool definitions and `functionCall` / `functionResponse` cycle.
//! - Local quick reference: [`REFERENCE.md`](./REFERENCE.md).
//!
//! ## Wire format differences from OpenAI / Anthropic worth knowing:
//!
//! - Top-level field is `contents` (plural), each with `role` (`user` or
//!   `model`) and `parts` (a list of typed parts). There is no `messages`
//!   array.
//! - `systemInstruction` is top-level, shaped like a content (one role,
//!   list of parts). Effectively always text parts in practice.
//! - Tool definitions live under `tools[].functionDeclarations[]` rather
//!   than at the top-level `tools[]`. Each tool block can ALSO carry
//!   built-in tool markers (`googleSearch: {}`, `codeExecution: {}`).
//! - Generation parameters are grouped under `generationConfig`, not
//!   top-level: `temperature`, `topP`, `topK`, `candidateCount`,
//!   `maxOutputTokens`, `stopSequences`, `responseMimeType`,
//!   `responseSchema`, `thinkingConfig`.
//! - Tool calls / responses are part variants (`functionCall`,
//!   `functionResponse`) inside the same `parts` array as text — closer
//!   to Anthropic's content-block shape than OpenAI's separate
//!   `tool_calls` field.
//!
//! Streaming uses the same response shape per SSE event — each `data:`
//! line is a partial `GenerateContentResponse` and the aggregator merges
//! them. Unlike Anthropic, there are no named event types and no explicit
//! block lifecycle; you just concatenate text parts and accumulate
//! `functionCall` args.
//!
//! Every leaf is wrapped in [`Fallible`] per the parser pattern:
//! `Option<T>` becomes `Option<Fallible<T>>`, and `Vec<T>` becomes
//! `Fallible<Vec<T>>` so one malformed element doesn't sink the rest.

use crate::loose::Fallible;
use serde::Deserialize;
use serde_json::{Map, Value};

// =============================================================================
// Request
// =============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiGenerateContentRequest {
    /// One entry per conversational turn. Roles: `user` or `model`. May be
    /// empty for an initial query that's entirely in `systemInstruction`
    /// (rare).
    pub contents: Fallible<Vec<GeminiContent>>,
    /// Top-level system instructions. Shaped like a single content (role +
    /// parts), but the role is effectively ignored — only `parts` matter.
    #[serde(rename = "systemInstruction")]
    pub system_instruction: Option<Fallible<GeminiContent>>,
    /// Tool definitions. Each entry may bundle one or more
    /// `functionDeclarations`, plus optional built-in tool markers
    /// (`googleSearch`, `codeExecution`, etc.). We preserve the raw shape;
    /// only `functionDeclarations` map to [`GenAiToolDefinition`].
    pub tools: Option<Fallible<Vec<GeminiToolEntry>>>,
    /// Constrains which tools the model may invoke. Shape:
    /// `{"functionCallingConfig": {"mode": "AUTO"|"ANY"|"NONE",
    /// "allowedFunctionNames": [...]}}`. Preserved verbatim onto
    /// `RequestParts.tool_choice`.
    #[serde(rename = "toolConfig")]
    pub tool_config: Option<Fallible<Value>>,
    /// Per-category safety thresholds. Preserved verbatim onto
    /// `RequestParts.request_metadata.safety_settings` (not modeled in
    /// GenAI semantic conventions today).
    #[serde(rename = "safetySettings")]
    pub safety_settings: Option<Fallible<Value>>,
    /// Sampling + length + thinking + structured-output knobs.
    #[serde(rename = "generationConfig")]
    pub generation_config: Option<Fallible<GeminiGenerationConfig>>,
    /// Reference to a previously-uploaded cached-content blob. Preserved
    /// verbatim onto `RequestParts.request_metadata.cached_content`.
    #[serde(rename = "cachedContent")]
    pub cached_content: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiContent {
    pub role: Option<Fallible<String>>,
    pub parts: Fallible<Vec<GeminiPart>>,
}

/// One part inside `contents[].parts[]`. Gemini uses a single shape where
/// exactly one of the typed fields is populated. We model the union as a
/// struct with all variants optional, plus a permissive `extra` for
/// forward-compatible fields (Google adds part types in minor versions).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiPart {
    pub text: Option<Fallible<String>>,
    /// Inline base64 binary (image/audio/video). `mimeType` + `data`.
    #[serde(rename = "inlineData")]
    pub inline_data: Option<Fallible<GeminiInlineData>>,
    /// URL reference (e.g. `gs://bucket/file`). `mimeType` + `fileUri`.
    #[serde(rename = "fileData")]
    pub file_data: Option<Fallible<GeminiFileData>>,
    /// Assistant turn — the model called a function. `name` + `args` (a
    /// JSON object).
    #[serde(rename = "functionCall")]
    pub function_call: Option<Fallible<GeminiFunctionCall>>,
    /// User turn — the result of a previous function call. `name` +
    /// `response` (a JSON object the model uses to continue).
    #[serde(rename = "functionResponse")]
    pub function_response: Option<Fallible<GeminiFunctionResponse>>,
    /// When `thinkingConfig.includeThoughts = true`, model thought parts
    /// arrive with `thought: true`. The actual text is in the `text`
    /// field of the same part.
    pub thought: Option<Fallible<bool>>,
    /// Any other fields Google adds. Preserved on the part for forward
    /// compatibility; surfaced into `NanogatewayUnknown` parts.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiInlineData {
    #[serde(rename = "mimeType")]
    pub mime_type: Option<Fallible<String>>,
    pub data: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiFileData {
    #[serde(rename = "mimeType")]
    pub mime_type: Option<Fallible<String>>,
    #[serde(rename = "fileUri")]
    pub file_uri: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiFunctionCall {
    pub name: Option<Fallible<String>>,
    /// Function arguments as a JSON object. Gemini ships these
    /// pre-parsed (unlike OpenAI's stringified `arguments`); we preserve
    /// the raw `Value` and stringify when mapping into `GenAiPart::ToolCall`.
    pub args: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiFunctionResponse {
    pub name: Option<Fallible<String>>,
    /// The function's return value, as a JSON object. Preserved verbatim.
    pub response: Option<Fallible<Value>>,
}

/// One entry in `tools[]`. Bundles function declarations and/or built-in
/// tool markers. We preserve the raw shape because Gemini adds built-in
/// tool variants per release.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiToolEntry {
    #[serde(rename = "functionDeclarations")]
    pub function_declarations: Option<Fallible<Vec<GeminiFunctionDeclaration>>>,
    /// Built-in tools (`googleSearch`, `codeExecution`, etc.) and any
    /// future additions land here.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiFunctionDeclaration {
    pub name: Option<Fallible<String>>,
    pub description: Option<Fallible<String>>,
    /// JSON Schema describing the function's parameters. Surfaced as
    /// `GenAiToolDefinition::Function.parameters`.
    pub parameters: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiGenerationConfig {
    pub temperature: Option<Fallible<f64>>,
    #[serde(rename = "topP")]
    pub top_p: Option<Fallible<f64>>,
    #[serde(rename = "topK")]
    pub top_k: Option<Fallible<i64>>,
    #[serde(rename = "candidateCount")]
    pub candidate_count: Option<Fallible<i64>>,
    #[serde(rename = "maxOutputTokens")]
    pub max_output_tokens: Option<Fallible<i64>>,
    #[serde(rename = "stopSequences")]
    pub stop_sequences: Option<Fallible<Vec<String>>>,
    #[serde(rename = "responseMimeType")]
    pub response_mime_type: Option<Fallible<String>>,
    #[serde(rename = "responseSchema")]
    pub response_schema: Option<Fallible<Value>>,
    /// `{"thinkingBudget": N, "includeThoughts": bool}`. Preserved
    /// verbatim and surfaced onto `RequestParts.reasoning`.
    #[serde(rename = "thinkingConfig")]
    pub thinking_config: Option<Fallible<Value>>,
}

// =============================================================================
// Response
// =============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiGenerateContentResponse {
    pub candidates: Fallible<Vec<GeminiCandidate>>,
    #[serde(rename = "usageMetadata")]
    pub usage_metadata: Option<Fallible<GeminiUsageMetadata>>,
    /// Model version string returned in the response — Gemini surfaces
    /// the exact deployed model variant here (e.g. `gemini-2.5-flash-001`).
    #[serde(rename = "modelVersion")]
    pub model_version: Option<Fallible<String>>,
    /// Server-assigned response identifier. Useful for cross-referencing
    /// with Google's request logs.
    #[serde(rename = "responseId")]
    pub response_id: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiCandidate {
    /// The candidate's generated content. Shape matches request `contents`:
    /// `{role: "model", parts: [...]}`.
    pub content: Option<Fallible<GeminiContent>>,
    /// Why generation stopped. Known: `STOP`, `MAX_TOKENS`, `SAFETY`,
    /// `RECITATION`, `LANGUAGE`, `BLOCKLIST`, `PROHIBITED_CONTENT`, `SPII`,
    /// `MALFORMED_FUNCTION_CALL`, `OTHER`, `FINISH_REASON_UNSPECIFIED`.
    /// Unknown values fall through to `Custom`.
    #[serde(rename = "finishReason")]
    pub finish_reason: Option<Fallible<String>>,
    pub index: Option<Fallible<i64>>,
    /// Per-category safety scores. Preserved verbatim.
    #[serde(rename = "safetyRatings")]
    pub safety_ratings: Option<Fallible<Value>>,
    /// Grounding metadata from web-search / file-search tool calls.
    /// Preserved verbatim.
    #[serde(rename = "groundingMetadata")]
    pub grounding_metadata: Option<Fallible<Value>>,
    /// Tokens in this candidate specifically (distinct from
    /// `usageMetadata.candidatesTokenCount` which sums all candidates).
    #[serde(rename = "tokenCount")]
    pub token_count: Option<Fallible<i64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GeminiUsageMetadata {
    #[serde(rename = "promptTokenCount")]
    pub prompt_token_count: Option<Fallible<i64>>,
    #[serde(rename = "candidatesTokenCount")]
    pub candidates_token_count: Option<Fallible<i64>>,
    #[serde(rename = "totalTokenCount")]
    pub total_token_count: Option<Fallible<i64>>,
    /// Tokens served from cached content (when `cachedContent` was set).
    #[serde(rename = "cachedContentTokenCount")]
    pub cached_content_token_count: Option<Fallible<i64>>,
    /// Tokens spent on thinking when `thinkingConfig.includeThoughts` is
    /// enabled.
    #[serde(rename = "thoughtsTokenCount")]
    pub thoughts_token_count: Option<Fallible<i64>>,
    /// Tokens spent on built-in tool prompts (web search, code execution).
    #[serde(rename = "toolUsePromptTokenCount")]
    pub tool_use_prompt_token_count: Option<Fallible<i64>>,
}

// =============================================================================
// Streaming
// =============================================================================
//
// Gemini's streaming wire format is simpler than Anthropic's: each SSE
// event's `data:` line is a partial `GenerateContentResponse`. The
// aggregator merges partials by concatenating per-candidate-index text
// parts and accumulating `functionCall.args` (Google may chunk args
// across multiple events for long argument bodies; we observe the final
// merged value).
//
// We reuse `GeminiGenerateContentResponse` as the streaming-event shape
// — no separate type needed. Alias for clarity at call sites: a
// streaming SSE event is a partial `GenerateContentResponse`. The
// aggregator handles merging across events.
pub type GeminiStreamEvent = GeminiGenerateContentResponse;
