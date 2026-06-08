//! Google AI Studio (Gemini) `generateContent` / `streamGenerateContent` parser.
//!
//! ## Reference docs
//!
//! Wire-format authority (link if a field below looks ambiguous):
//!
//! - [`models.generateContent` REST reference](https://ai.google.dev/api/generate-content) —
//!   request body, response body, all enums.
//! - [`models.streamGenerateContent`](https://ai.google.dev/api/generate-content#method:-models.streamgeneratecontent) —
//!   identical request shape; response is an SSE stream where each
//!   event's `data:` is a partial `GenerateContentResponse`.
//! - [`Content` / `Part` schema](https://ai.google.dev/api/caching#Content) —
//!   the polymorphic content-block shape.
//! - [`GenerationConfig`](https://ai.google.dev/api/generate-content#GenerationConfig) —
//!   sampling, max tokens, response format, thinking config.
//! - [Function calling](https://ai.google.dev/gemini-api/docs/function-calling) —
//!   `FunctionDeclaration`, `functionCall`, `functionResponse`.
//! - [`UsageMetadata`](https://ai.google.dev/api/generate-content#UsageMetadata) —
//!   token-count breakdown (prompt / candidates / cached / thoughts / tool-use).
//! - [OTel GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/) —
//!   target schema for `RequestParts` / `ResponseParts` we emit.
//! - Local quick reference:
//!   [`REFERENCE.md`](./REFERENCE.md) — field-by-field wire shape,
//!   finish-reason mapping, streaming format, in one place.
//!
//! ## Wire-format adaptations
//!
//! Differences from OpenAI / Anthropic worth knowing when reading the
//! mapping below:
//!
//! 1. There is no `messages[]` field — the top-level is `contents`
//!    (plural), each with `role` + `parts`. Roles are `user` and `model`
//!    (not `assistant`).
//! 2. `systemInstruction` is a top-level field shaped like a single
//!    content (role + parts). Text-only in practice; role is ignored.
//! 3. Tool calls / responses are `functionCall` / `functionResponse`
//!    parts inside the same `parts[]` array as text — close in spirit
//!    to Anthropic's content-block model.
//! 4. Tool definitions live under `tools[].functionDeclarations[]`. Each
//!    `tools[]` entry can ALSO carry built-in tool markers
//!    (`googleSearch: {}`, `codeExecution: {}`); those become
//!    [`GenAiToolDefinition::Generic`] with the marker as `type`.
//! 5. Generation parameters are nested under `generationConfig`
//!    (`temperature`, `topP`, `topK`, `maxOutputTokens`, `stopSequences`,
//!    `thinkingConfig`, …).
//! 6. Streaming uses the same response shape per SSE event — each
//!    `data:` is a partial `GenerateContentResponse`, no named events,
//!    no explicit content-block lifecycle. The aggregator merges
//!    partials by concatenating per-index text parts and accumulating
//!    `functionCall.args`.

pub mod types;

use crate::extractor::{IntoGenAi, LooseParseFromBytes, loose_extract, loose_extract_from_value};
use crate::loose::{Fallible, Loose, ParseErr, ParseErrorKind, ParseErrorScope};
use crate::parsers::shared::{ok_nonempty, opt_into_ok, sse, wrap_ok};
use crate::parts::{
    ChatCompletionRequestParts, ChatCompletionResponseParts, RequestParts, ResponseParts,
    SamplingParams, TokenUsage,
};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownModality,
    GenAiKnownRole, GenAiModality, GenAiOutputMessage, GenAiPart, GenAiRole, GenAiToolDefinition,
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub use types::{
    GeminiCandidate, GeminiContent, GeminiFileData, GeminiFunctionCall, GeminiFunctionDeclaration,
    GeminiFunctionResponse, GeminiGenerateContentRequest, GeminiGenerateContentResponse,
    GeminiGenerationConfig, GeminiInlineData, GeminiPart, GeminiStreamEvent, GeminiToolEntry,
    GeminiUsageMetadata,
};

// =============================================================================
// Stage 2: typed mirrors -> OTel parts
// (Stage 1 is the blanket impl in `crate::extractor`.)
// =============================================================================

impl IntoGenAi<RequestParts> for GeminiGenerateContentRequest {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> RequestParts {
        // Destructure `generationConfig` once and move each field into its
        // SamplingParams / RequestParts slot. Avoids cloning each leaf
        // (temperature, stop_sequences can be deep).
        let GeminiGenerationConfig {
            temperature,
            top_p,
            top_k,
            candidate_count,
            max_output_tokens,
            stop_sequences,
            response_mime_type,
            // Not surfaced today — see `request_metadata` below.
            response_schema: _,
            thinking_config,
        } = opt_into_ok(self.generation_config).unwrap_or_default();

        let sampling = SamplingParams {
            temperature,
            top_p,
            // Gemini's topK is i64 on the wire; OTel SamplingParams
            // expects f64. Lift on the Ok path; preserve Err.
            top_k: top_k.map(|f| f.map(|k| k as f64)),
            max_tokens: max_output_tokens,
            // Gemini has no frequency / presence penalties.
            frequency_penalty: None,
            presence_penalty: None,
        };

        // candidate_count is `Option<Fallible<i64>>` on the wire and we
        // surface it on `RequestParts.choice_count: Option<Fallible<u32>>`.
        // Gemini documents the value in 1..=8; `try_from` records a parse
        // error rather than silently truncating if a provider returns
        // anything outside u32 range.
        let choice_count = candidate_count.map(|f| match f {
            Fallible::Ok(n) => match u32::try_from(n) {
                Ok(v) => Fallible::Ok(v),
                Err(_) => {
                    ParseErr::capture_with_context(
                        ParseErrorKind::UnexpectedShape,
                        format!("candidateCount out of u32 range: {n}"),
                    );
                    Fallible::Ok(0)
                }
            },
            Fallible::Err(e) => Fallible::Err(e),
        });

        // `request_metadata` mirrors Anthropic's literal top-level `metadata`
        // field. Gemini has no equivalent, so leave it empty rather than
        // synthesize one from Gemini-specific extras (safetySettings,
        // cachedContent, responseSchema). A future unified strategy for
        // reporting provider-specific 'extra' fields will plumb those
        // through a dedicated attribute. See review on #141.
        let request_metadata = None;

        // System instructions — top-level systemInstruction is one content
        // (role + parts). We pull just the parts; role is effectively
        // ignored (Gemini treats it as fixed regardless of what's set).
        let system_instructions: Option<Fallible<Vec<GenAiPart>>> = match self.system_instruction {
            Some(Fallible::Ok(content)) => {
                let parts = parts_to_genai(content.parts);
                ok_nonempty(parts)
            }
            Some(Fallible::Err(e)) => Some(Fallible::Err(e)),
            None => None,
        };

        // Messages — flatten `contents[]` into GenAiInputMessage. Each
        // content's role + parts becomes one input message.
        let messages: Option<Fallible<Vec<GenAiInputMessage>>> = match self.contents {
            Fallible::Ok(contents) => {
                let mut out: Vec<GenAiInputMessage> = Vec::with_capacity(contents.len());
                for content in contents {
                    let role_str = opt_into_ok(content.role).unwrap_or_default();
                    let role = gemini_role_to_genai(role_str.as_str());
                    let parts = parts_to_genai(content.parts);
                    out.push(GenAiInputMessage {
                        role,
                        parts,
                        name: None,
                    });
                }
                ok_nonempty(out)
            }
            Fallible::Err(e) => Some(Fallible::Err(e)),
        };

        // Tool definitions — flatten `tools[].functionDeclarations[]` plus
        // built-in tool markers. One `tools[]` entry may produce multiple
        // GenAiToolDefinition entries.
        let tool_definitions = tools_to_genai(self.tools);

        RequestParts::chat_completion(ChatCompletionRequestParts {
            model: None, // gemini puts model in the URL, not the body
            messages,
            system_instructions,
            tool_definitions,
            sampling,
            stream: None, // streaming is URL-driven (:streamGenerateContent), not a body field
            seed: None,
            stop_sequences,
            choice_count,
            output_type: response_mime_type,
            tool_choice: self.tool_config,
            request_metadata,
            reasoning: thinking_config,
            // Gemini has no header-based conversation/session identifier;
            // populated by the dispatch layer for providers that do.
            conversation_id: None,
        })
    }
}

impl IntoGenAi<ResponseParts> for GeminiGenerateContentResponse {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
        let usage = match opt_into_ok(self.usage_metadata) {
            Some(u) => TokenUsage {
                input: u.prompt_token_count,
                output: u.candidates_token_count,
                cache_creation: None,
                cache_read: u.cached_content_token_count,
                reasoning: u.thoughts_token_count,
            },
            None => TokenUsage::default(),
        };

        // One output message per candidate. Gemini's `index` field tells
        // the natural ordering; we preserve input order from the response
        // since candidates already arrive in index order in practice.
        type CandidateOutput = (
            Option<Fallible<Vec<GenAiOutputMessage>>>,
            Option<Fallible<Vec<GenAiFinishReason>>>,
        );
        let (messages, finish_reasons): CandidateOutput = match self.candidates {
            Fallible::Ok(candidates) => {
                let mut out_msgs: Vec<GenAiOutputMessage> = Vec::with_capacity(candidates.len());
                let mut finish: Vec<GenAiFinishReason> = Vec::with_capacity(candidates.len());
                for cand in candidates {
                    let content = opt_into_ok(cand.content);
                    let (role, parts) = match content {
                        Some(c) => {
                            let role_str = opt_into_ok(c.role).unwrap_or_default();
                            let role = gemini_role_to_genai(role_str.as_str());
                            let parts = parts_to_genai(c.parts);
                            (role, parts)
                        }
                        None => (GenAiKnownRole::Assistant.into(), Vec::new()),
                    };
                    let finish_reason = match opt_into_ok(cand.finish_reason) {
                        Some(s) => gemini_finish_reason_to_genai(&s),
                        None => {
                            // OTel spec requires output messages to carry a
                            // finish_reason — fall back to "Custom" with an
                            // empty string + a recorded error so the parse
                            // produces partial data rather than nothing.
                            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
                            GenAiFinishReason::Custom(String::new())
                        }
                    };
                    finish.push(finish_reason.clone());
                    out_msgs.push(GenAiOutputMessage {
                        role,
                        parts,
                        finish_reason,
                        name: None,
                    });
                }
                (ok_nonempty(out_msgs), ok_nonempty(finish))
            }
            Fallible::Err(e) => (Some(Fallible::Err(e.clone())), Some(Fallible::Err(e))),
        };

        ResponseParts::chat_completion(ChatCompletionResponseParts {
            messages,
            response_id: self.response_id,
            response_model: self.model_version,
            finish_reasons,
            usage,
        })
    }
}

// =============================================================================
// Helpers
// =============================================================================

/// Map a Gemini wire-role string to a [`GenAiRole`]. Gemini uses `user`
/// and `model`; we map both to canonical GenAI roles. Anything else
/// becomes [`GenAiRole::Custom`] with an `UnknownRole` error recorded.
fn gemini_role_to_genai(role: &str) -> GenAiRole {
    match role {
        "user" => GenAiKnownRole::User.into(),
        // Gemini uses `model` where OpenAI/Anthropic use `assistant`.
        "model" => GenAiKnownRole::Assistant.into(),
        "" => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            GenAiKnownRole::User.into()
        }
        other => {
            ParseErr::capture_with_context(ParseErrorKind::UnknownRole, other.to_owned());
            GenAiRole::Custom(other.to_owned())
        }
    }
}

/// Convert a `Fallible<Vec<GeminiPart>>` into a `Vec<GenAiPart>`. Per-element
/// failures capture themselves via the active `ParseErrorScope`.
fn parts_to_genai(parts: Fallible<Vec<GeminiPart>>) -> Vec<GenAiPart> {
    match parts {
        Fallible::Ok(ps) => ps.into_iter().map(convert_part).collect(),
        Fallible::Err(_) => Vec::new(),
    }
}

/// Map one [`GeminiPart`] into a [`GenAiPart`]. The union here is
/// "exactly one of {text, inlineData, fileData, functionCall,
/// functionResponse} is populated" — we dispatch on which field is
/// `Some` and ignore the rest. If none are populated, surface as
/// [`GenAiPart::NanogatewayUnknown`] with the original `extra` map.
///
/// Reference: [`Part` schema in the Gemini API](https://ai.google.dev/api/caching#Part).
fn convert_part(part: GeminiPart) -> GenAiPart {
    // Destructure once so each field becomes an owned local. This avoids
    // cloning to "peek" at thought/text before deciding the variant, and
    // — equally important — makes a future Gemini-side field addition a
    // compile error rather than a silent drop.
    let GeminiPart {
        text,
        inline_data,
        file_data,
        function_call,
        function_response,
        thought,
        extra,
    } = part;
    let text = opt_into_ok(text);
    let is_thought = matches!(opt_into_ok(thought), Some(true));

    // Thought-text variant: when `thought: true`, the `text` field carries
    // a reasoning snippet rather than user-visible output. Otherwise it's
    // plain text. One consumption of `text` either way — no clone.
    if let Some(content) = text {
        return if is_thought {
            GenAiPart::Reasoning { content }
        } else {
            GenAiPart::Text { content }
        };
    }

    if let Some(inline) = opt_into_ok(inline_data) {
        let mime = opt_into_ok(inline.mime_type);
        let modality = modality_for_mime(mime.as_deref());
        let data = opt_into_ok(inline.data).unwrap_or_default();
        return GenAiPart::Blob {
            modality,
            mime_type: mime,
            content: data,
        };
    }

    if let Some(file) = opt_into_ok(file_data) {
        let mime = opt_into_ok(file.mime_type);
        let modality = modality_for_mime(mime.as_deref());
        let uri = opt_into_ok(file.file_uri).unwrap_or_default();
        return GenAiPart::Uri {
            modality,
            mime_type: mime,
            uri,
        };
    }

    if let Some(call) = opt_into_ok(function_call) {
        let name = opt_into_ok(call.name).unwrap_or_default();
        let args = opt_into_ok(call.args).unwrap_or(Value::Object(Map::new()));
        return GenAiPart::ToolCall {
            id: None, // Gemini does not assign tool-call IDs on the wire
            name,
            arguments: args,
        };
    }

    if let Some(resp) = opt_into_ok(function_response) {
        let response = opt_into_ok(resp.response).unwrap_or(Value::Object(Map::new()));
        return GenAiPart::ToolCallResponse { id: None, response };
    }

    // No recognized variant — preserve the raw extras.
    ParseErr::capture_with_kind(ParseErrorKind::UnknownContentBlock);
    GenAiPart::NanogatewayUnknown {
        content: Value::Object(extra),
    }
}

/// Best-effort modality guess from a MIME type prefix. The GenAI spec
/// only enumerates `Image` / `Audio` / `Video` as known modalities; text
/// and unknown types fall through to [`GenAiModality::Custom`] with the
/// MIME-type group as the label (matching how OTel attributes are
/// expected to surface non-enumerated modalities).
fn modality_for_mime(mime: Option<&str>) -> GenAiModality {
    let Some(m) = mime else {
        return GenAiModality::Custom("unknown".to_owned());
    };
    if m.starts_with("image/") {
        GenAiKnownModality::Image.into()
    } else if m.starts_with("audio/") {
        GenAiKnownModality::Audio.into()
    } else if m.starts_with("video/") {
        GenAiKnownModality::Video.into()
    } else if m.starts_with("text/") || m == "application/json" {
        GenAiModality::Custom("text".to_owned())
    } else {
        GenAiModality::Custom("unknown".to_owned())
    }
}

/// Convert the `tools[]` field (a list of `GeminiToolEntry`) into
/// flattened `GenAiToolDefinition` entries. Each entry may contribute
/// zero or more `Function` definitions (from `functionDeclarations`)
/// plus zero or more `Generic` markers (from built-in tool keys like
/// `googleSearch`, `codeExecution`).
fn tools_to_genai(
    tools: Option<Fallible<Vec<GeminiToolEntry>>>,
) -> Option<Fallible<Vec<GenAiToolDefinition>>> {
    let entries = match tools {
        Some(Fallible::Ok(v)) => v,
        Some(Fallible::Err(e)) => return Some(Fallible::Err(e)),
        None => return None,
    };

    let mut out: Vec<GenAiToolDefinition> = Vec::new();
    for entry in entries {
        // functionDeclarations -> Function tools
        if let Some(Fallible::Ok(decls)) = entry.function_declarations {
            for decl in decls {
                let name = opt_into_ok(decl.name).unwrap_or_default();
                if name.is_empty() {
                    ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
                    continue;
                }
                out.push(GenAiToolDefinition::Function {
                    name,
                    description: opt_into_ok(decl.description),
                    parameters: opt_into_ok(decl.parameters),
                });
            }
        }
        // Built-in tool markers — every other key in the entry's extra map
        // becomes a Generic tool definition with the key as `type` and
        // the same string as `name` (Gemini built-ins don't have user-
        // chosen names).
        for (key, val) in entry.extra {
            let extra = match val {
                Value::Object(m) => m,
                _ => {
                    let mut m = Map::new();
                    m.insert(key.clone(), val);
                    m
                }
            };
            out.push(GenAiToolDefinition::Generic {
                r#type: key.clone(),
                name: key,
                extra,
            });
        }
    }
    ok_nonempty(out)
}

/// Map Gemini's `finishReason` enum to GenAI's. Unknown values become
/// [`GenAiFinishReason::Custom`] with an `UnknownFinishReason` error.
fn gemini_finish_reason_to_genai(reason: &str) -> GenAiFinishReason {
    match reason {
        "STOP" | "FINISH_REASON_STOP" => GenAiKnownFinishReason::Stop.into(),
        "MAX_TOKENS" => GenAiKnownFinishReason::Length.into(),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            GenAiKnownFinishReason::ContentFilter.into()
        }
        "MALFORMED_FUNCTION_CALL" => GenAiKnownFinishReason::Error.into(),
        "" | "FINISH_REASON_UNSPECIFIED" => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            GenAiFinishReason::Custom(String::new())
        }
        other => {
            ParseErr::capture_with_context(ParseErrorKind::UnknownFinishReason, other.to_owned());
            GenAiFinishReason::Custom(other.to_owned())
        }
    }
}

// =============================================================================
// Function-pointer entry points (request / response)
// =============================================================================

/// `_parts` is unused: Gemini puts no routing-relevant signal in the request
/// head. Signature matches [`crate::parsers::RequestParser`].
pub fn parse_request(_parts: &http::request::Parts, value: &Value) -> Loose<RequestParts> {
    loose_extract_from_value::<GeminiGenerateContentRequest, RequestParts>(value)
}

pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<GeminiGenerateContentResponse, ResponseParts>(bytes)
}

// =============================================================================
// Streaming aggregation
// =============================================================================
//
// Gemini's streaming endpoint ships partial `GenerateContentResponse`s
// in one of two wire formats:
//
// - **SSE** (`?alt=sse`): each `data:` event is a partial response,
//   `data: {json}\n\n`. AI Studio + Vertex both serve this when asked.
// - **JSON array** (default): the body is a single JSON array whose
//   elements are partial responses, `[{partial}, {partial}, ...]`. Both
//   APIs return this when `alt=sse` is omitted.
//
// We sniff the first non-whitespace byte (`[` → array; else SSE). After
// the format is decoded, both paths merge partials the same way:
//
// - For each candidate (keyed by `index`):
//   - role: take the first non-empty value
//   - parts: per-position, concatenate text deltas; for functionCall,
//     accumulate name + args (Google may chunk args across events for
//     long argument bodies)
//   - finish_reason: take the latest non-empty value
// - usageMetadata: take the latest non-empty value (Google sends the
//   final aggregate on the last event in practice)
// - modelVersion / responseId: take the first non-empty value
//
// After aggregation we reuse the non-streaming `IntoGenAi` impl on the
// merged `GeminiGenerateContentResponse` so the OTel mapping logic
// stays in one place.

pub fn parse_streaming_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<GeminiStreamAggregator, ResponseParts>(bytes)
}

/// Stage-1 mirror for the streaming body. Collects partial
/// `GeminiStreamEvent`s into an in-memory list; per-event JSON failures
/// capture themselves via the active `ParseErrorScope`.
#[derive(Debug, Default)]
pub struct GeminiStreamAggregator {
    events: Vec<GeminiStreamEvent>,
}

impl LooseParseFromBytes for GeminiStreamAggregator {
    fn loose_parse(bytes: &[u8], _scope: &ParseErrorScope) -> Self {
        if first_nonws_byte(bytes) == Some(b'[') {
            Self::parse_json_array(bytes)
        } else {
            Self::parse_sse(bytes)
        }
    }
}

impl GeminiStreamAggregator {
    fn parse_sse(bytes: &[u8]) -> Self {
        let sse_events = sse::parse_events(bytes);
        let mut events = Vec::new();
        for evt in sse_events {
            let data = evt.data;
            let trimmed = data.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Drop the SSE-conventional `[DONE]` sentinel if any upstream
            // proxy injects it (not standard Gemini but defensive).
            if trimmed == "[DONE]" {
                continue;
            }
            match serde_json::from_str::<GeminiStreamEvent>(&data) {
                Ok(partial) => events.push(partial),
                Err(_) => {
                    ParseErr::capture_with_kind(ParseErrorKind::InvalidJson);
                }
            }
        }
        Self { events }
    }

    /// Parse the JSON-array variant. Element-by-element via `Vec<Value>`
    /// so a single structurally-broken element doesn't sink the rest —
    /// matches the per-event resilience of the SSE path.
    fn parse_json_array(bytes: &[u8]) -> Self {
        let Ok(raw): Result<Vec<Value>, _> = serde_json::from_slice(bytes) else {
            ParseErr::capture_with_kind(ParseErrorKind::InvalidJson);
            return Self::default();
        };
        let mut events = Vec::with_capacity(raw.len());
        for elem in raw {
            match serde_json::from_value::<GeminiStreamEvent>(elem) {
                Ok(partial) => events.push(partial),
                Err(_) => {
                    ParseErr::capture_with_kind(ParseErrorKind::InvalidJson);
                }
            }
        }
        Self { events }
    }
}

fn first_nonws_byte(bytes: &[u8]) -> Option<u8> {
    bytes.iter().copied().find(|b| !b.is_ascii_whitespace())
}

impl IntoGenAi<ResponseParts> for GeminiStreamAggregator {
    fn into_gen_ai(self, scope: &ParseErrorScope) -> ResponseParts {
        if self.events.is_empty() {
            return ResponseParts::default();
        }
        let mut acc = StreamAcc::default();
        for partial in self.events {
            acc.merge(partial);
        }
        acc.into_response().into_gen_ai(scope)
    }
}

/// Streaming aggregator state. Per-candidate accumulators keyed by index
/// preserve ordering and let multiple candidates be assembled in
/// parallel (rare but spec-allowed via `candidateCount > 1`).
#[derive(Debug, Default)]
struct StreamAcc {
    candidates: BTreeMap<i64, CandidateAcc>,
    usage: Option<GeminiUsageMetadata>,
    model_version: Option<String>,
    response_id: Option<String>,
}

#[derive(Debug, Default)]
struct CandidateAcc {
    role: Option<String>,
    /// Per-position part accumulator. Indexed by the position the part
    /// occupies in `parts[]` across all merged events. Gemini ships each
    /// streaming event with a `parts: [...]` slice; we treat parts at
    /// matching wire positions as the same logical part being filled in
    /// progressively. For multi-part responses Google generally emits
    /// each part on its own event, so per-position merging is enough.
    parts: BTreeMap<usize, PartAcc>,
    finish_reason: Option<String>,
    safety_ratings: Option<Value>,
    grounding_metadata: Option<Value>,
    token_count: Option<i64>,
}

#[derive(Debug, Default)]
struct PartAcc {
    text: Option<String>,
    inline_data: Option<GeminiInlineData>,
    file_data: Option<GeminiFileData>,
    function_call_name: Option<String>,
    /// Function-call arguments may arrive across multiple events as a
    /// progressively-built JSON object. We merge by taking the latest
    /// non-null value, which matches what Gemini emits in practice
    /// (each event ships the cumulative args, not a delta).
    function_call_args: Option<Value>,
    function_response_name: Option<String>,
    function_response_value: Option<Value>,
    thought: Option<bool>,
    extra: Map<String, Value>,
}

impl StreamAcc {
    fn merge(&mut self, partial: GeminiStreamEvent) {
        if let Some(Fallible::Ok(mv)) = partial.model_version
            && self.model_version.is_none()
        {
            self.model_version = Some(mv);
        }
        if let Some(Fallible::Ok(rid)) = partial.response_id
            && self.response_id.is_none()
        {
            self.response_id = Some(rid);
        }
        if let Some(Fallible::Ok(u)) = partial.usage_metadata {
            self.usage = Some(merge_usage(self.usage.take(), u));
        }

        if let Fallible::Ok(cands) = partial.candidates {
            for (wire_idx, cand) in cands.into_iter().enumerate() {
                let key = opt_into_ok(cand.index.clone()).unwrap_or(wire_idx as i64);
                let acc = self.candidates.entry(key).or_default();
                acc.merge_candidate(cand);
            }
        }
    }

    fn into_response(self) -> GeminiGenerateContentResponse {
        let candidates: Vec<GeminiCandidate> = self
            .candidates
            .into_iter()
            .map(|(idx, acc)| acc.into_candidate(idx))
            .collect();
        GeminiGenerateContentResponse {
            candidates: Fallible::Ok(candidates),
            usage_metadata: self.usage.map(Fallible::Ok),
            model_version: wrap_ok(self.model_version),
            response_id: wrap_ok(self.response_id),
        }
    }
}

impl CandidateAcc {
    fn merge_candidate(&mut self, cand: GeminiCandidate) {
        if let Some(Fallible::Ok(c)) = cand.content {
            if self.role.is_none()
                && let Some(Fallible::Ok(r)) = c.role
            {
                self.role = Some(r);
            }
            if let Fallible::Ok(parts) = c.parts {
                for (pos, part) in parts.into_iter().enumerate() {
                    let acc = self.parts.entry(pos).or_default();
                    acc.merge_part(part);
                }
            }
        }
        if let Some(Fallible::Ok(fr)) = cand.finish_reason {
            self.finish_reason = Some(fr);
        }
        if let Some(Fallible::Ok(sr)) = cand.safety_ratings {
            self.safety_ratings = Some(sr);
        }
        if let Some(Fallible::Ok(gm)) = cand.grounding_metadata {
            self.grounding_metadata = Some(gm);
        }
        if let Some(Fallible::Ok(tc)) = cand.token_count {
            self.token_count = Some(tc);
        }
    }

    fn into_candidate(self, idx: i64) -> GeminiCandidate {
        let parts: Vec<GeminiPart> = self.parts.into_values().map(PartAcc::into_part).collect();
        let content = if parts.is_empty() && self.role.is_none() {
            None
        } else {
            Some(Fallible::Ok(GeminiContent {
                role: wrap_ok(self.role),
                parts: Fallible::Ok(parts),
            }))
        };
        GeminiCandidate {
            content,
            finish_reason: wrap_ok(self.finish_reason),
            index: Some(Fallible::Ok(idx)),
            safety_ratings: self.safety_ratings.map(Fallible::Ok),
            grounding_metadata: self.grounding_metadata.map(Fallible::Ok),
            token_count: wrap_ok(self.token_count),
        }
    }
}

impl PartAcc {
    fn merge_part(&mut self, part: GeminiPart) {
        if let Some(Fallible::Ok(t)) = part.text {
            // Text deltas concatenate; if no text yet, start the buffer.
            self.text.get_or_insert_with(String::new).push_str(&t);
        }
        if let Some(Fallible::Ok(d)) = part.inline_data {
            self.inline_data = Some(d);
        }
        if let Some(Fallible::Ok(d)) = part.file_data {
            self.file_data = Some(d);
        }
        if let Some(Fallible::Ok(call)) = part.function_call {
            if let Some(Fallible::Ok(n)) = call.name {
                self.function_call_name = Some(n);
            }
            if let Some(Fallible::Ok(a)) = call.args {
                self.function_call_args = Some(a);
            }
        }
        if let Some(Fallible::Ok(resp)) = part.function_response {
            if let Some(Fallible::Ok(n)) = resp.name {
                self.function_response_name = Some(n);
            }
            if let Some(Fallible::Ok(v)) = resp.response {
                self.function_response_value = Some(v);
            }
        }
        if let Some(Fallible::Ok(th)) = part.thought {
            self.thought = Some(th);
        }
        for (k, v) in part.extra {
            self.extra.insert(k, v);
        }
    }

    fn into_part(self) -> GeminiPart {
        let function_call =
            if self.function_call_name.is_some() || self.function_call_args.is_some() {
                Some(Fallible::Ok(GeminiFunctionCall {
                    name: wrap_ok(self.function_call_name),
                    args: self.function_call_args.map(Fallible::Ok),
                }))
            } else {
                None
            };
        let function_response =
            if self.function_response_name.is_some() || self.function_response_value.is_some() {
                Some(Fallible::Ok(GeminiFunctionResponse {
                    name: wrap_ok(self.function_response_name),
                    response: self.function_response_value.map(Fallible::Ok),
                }))
            } else {
                None
            };
        GeminiPart {
            text: wrap_ok(self.text),
            inline_data: self.inline_data.map(Fallible::Ok),
            file_data: self.file_data.map(Fallible::Ok),
            function_call,
            function_response,
            thought: wrap_ok(self.thought),
            extra: self.extra,
        }
    }
}

/// Merge two `GeminiUsageMetadata` payloads — Gemini sends progressively
/// larger aggregates across streaming events, so "later non-None value
/// wins" per field gives the correct final state.
fn merge_usage(
    prev: Option<GeminiUsageMetadata>,
    next: GeminiUsageMetadata,
) -> GeminiUsageMetadata {
    let p = prev.unwrap_or_default();
    GeminiUsageMetadata {
        prompt_token_count: next.prompt_token_count.or(p.prompt_token_count),
        candidates_token_count: next.candidates_token_count.or(p.candidates_token_count),
        total_token_count: next.total_token_count.or(p.total_token_count),
        cached_content_token_count: next
            .cached_content_token_count
            .or(p.cached_content_token_count),
        thoughts_token_count: next.thoughts_token_count.or(p.thoughts_token_count),
        tool_use_prompt_token_count: next
            .tool_use_prompt_token_count
            .or(p.tool_use_prompt_token_count),
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::shared::test_helpers::{loose_chat, loose_chat_response, opt_ok};

    /// Shadow [`parse_request`] inside tests so the existing assertions
    /// keep their `parse_request(bytes)` shape. The production parser
    /// now takes a pre-parsed `Value` (parsed once at dispatch time by
    /// the proxy), so test inputs need a bytes → Value step. Gemini
    /// doesn't read the request head, so the empty `Parts` is correct.
    fn parse_request(bytes: &[u8]) -> Loose<RequestParts> {
        let v: serde_json::Value = serde_json::from_slice(bytes).expect("test json");
        let parts = http::Request::new(()).into_parts().0;
        super::parse_request(&parts, &v)
    }

    // ---------- Request mapping ----------

    #[test]
    fn request_minimal_text() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[{"text":"hi"}]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[0].parts.len(), 1);
        assert!(matches!(&msgs[0].parts[0], GenAiPart::Text { content } if content == "hi"));
    }

    #[test]
    fn request_model_role_maps_to_assistant() {
        // Gemini wire role `model` → GenAi `Assistant`.
        let bytes = br#"{
            "contents":[
                {"role":"user","parts":[{"text":"hi"}]},
                {"role":"model","parts":[{"text":"hello"}]}
            ]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].role, GenAiKnownRole::Assistant.into());
    }

    #[test]
    fn request_unknown_role_records_error_and_falls_through_to_custom() {
        let bytes = br#"{
            "contents":[{"role":"system","parts":[{"text":"x"}]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        // `system` isn't a valid Gemini role — recorded as UnknownRole.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnknownRole)),
            "expected UnknownRole, got: {:?}",
            loose.errors
        );
    }

    #[test]
    fn request_system_instruction_pulls_parts() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[{"text":"hi"}]}],
            "systemInstruction":{"parts":[{"text":"you are concise"}]}
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let sys = opt_ok(&loose.value.system_instructions);
        assert_eq!(sys.len(), 1);
        assert!(matches!(&sys[0], GenAiPart::Text { content } if content == "you are concise"));
    }

    #[test]
    fn request_function_call_part_maps_to_tool_call() {
        let bytes = br#"{
            "contents":[
                {"role":"user","parts":[{"text":"weather?"}]},
                {"role":"model","parts":[{"functionCall":{"name":"get_weather","args":{"city":"Tokyo"}}}]}
            ]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 2);
        let model_parts = &msgs[1].parts;
        assert_eq!(model_parts.len(), 1);
        match &model_parts[0] {
            GenAiPart::ToolCall {
                name, arguments, ..
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(arguments.get("city").and_then(Value::as_str), Some("Tokyo"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn request_function_response_part_maps_to_tool_call_response() {
        let bytes = br#"{
            "contents":[
                {"role":"user","parts":[{"functionResponse":{"name":"get_weather","response":{"temp":15}}}]}
            ]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::ToolCallResponse { response, .. } => {
                assert_eq!(response.get("temp").and_then(Value::as_i64), Some(15));
            }
            other => panic!("expected ToolCallResponse, got {other:?}"),
        }
    }

    #[test]
    fn request_inline_data_image_maps_to_blob() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[
                {"text":"what's this?"},
                {"inlineData":{"mimeType":"image/jpeg","data":"AAAA"}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        let part = &msgs[0].parts[1];
        match part {
            GenAiPart::Blob {
                mime_type, content, ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("image/jpeg"));
                assert_eq!(content, "AAAA");
            }
            other => panic!("expected Blob, got {other:?}"),
        }
    }

    #[test]
    fn request_file_data_maps_to_uri() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[
                {"fileData":{"mimeType":"image/png","fileUri":"gs://bucket/img.png"}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::Uri { uri, mime_type, .. } => {
                assert_eq!(uri, "gs://bucket/img.png");
                assert_eq!(mime_type.as_deref(), Some("image/png"));
            }
            other => panic!("expected Uri, got {other:?}"),
        }
    }

    #[test]
    fn request_thought_text_maps_to_reasoning() {
        let bytes = br#"{
            "contents":[{"role":"model","parts":[
                {"thought":true,"text":"let me think..."},
                {"text":"the answer is 42"}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        let parts = &msgs[0].parts;
        assert_eq!(parts.len(), 2);
        assert!(
            matches!(&parts[0], GenAiPart::Reasoning { content } if content == "let me think...")
        );
        assert!(matches!(&parts[1], GenAiPart::Text { content } if content == "the answer is 42"));
    }

    #[test]
    fn request_unknown_part_kind_records_error() {
        // No recognized field — falls through to NanogatewayUnknown.
        let bytes = br#"{
            "contents":[{"role":"user","parts":[{"weirdNewField":{}}]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::NanogatewayUnknown { .. }
        ));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnknownContentBlock))
        );
    }

    #[test]
    fn request_generation_config_flattens_to_sampling() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[{"text":"x"}]}],
            "generationConfig":{
                "temperature":0.7,
                "topP":0.95,
                "topK":40,
                "maxOutputTokens":1024,
                "stopSequences":["END"],
                "candidateCount":2,
                "responseMimeType":"application/json",
                "thinkingConfig":{"thinkingBudget":512}
            }
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let p = &loose.value;
        assert_eq!(*opt_ok(&p.sampling.temperature), 0.7);
        assert_eq!(*opt_ok(&p.sampling.top_p), 0.95);
        assert_eq!(*opt_ok(&p.sampling.top_k), 40.0);
        assert_eq!(*opt_ok(&p.sampling.max_tokens), 1024);
        assert_eq!(opt_ok(&p.stop_sequences), &vec!["END".to_owned()]);
        assert_eq!(*opt_ok(&p.choice_count), 2_u32);
        assert_eq!(opt_ok(&p.output_type), "application/json");
        // Reasoning preserved as raw Value.
        assert!(p.reasoning.is_some());
    }

    #[test]
    fn request_tools_flattens_function_declarations() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[{"text":"x"}]}],
            "tools":[{
                "functionDeclarations":[
                    {"name":"get_weather","description":"Get weather","parameters":{"type":"object"}},
                    {"name":"get_time"}
                ]
            }]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let tools = opt_ok(&loose.value.tool_definitions);
        assert_eq!(tools.len(), 2);
        match &tools[0] {
            GenAiToolDefinition::Function {
                name,
                description,
                parameters,
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(description.as_deref(), Some("Get weather"));
                assert!(parameters.is_some());
            }
            other @ GenAiToolDefinition::Generic { .. } => {
                panic!("expected Function, got {other:?}")
            }
        }
    }

    #[test]
    fn request_builtin_tool_marker_maps_to_generic() {
        let bytes = br#"{
            "contents":[{"role":"user","parts":[{"text":"x"}]}],
            "tools":[{"googleSearch":{}}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let tools = opt_ok(&loose.value.tool_definitions);
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Generic { r#type, name, .. } => {
                assert_eq!(r#type, "googleSearch");
                assert_eq!(name, "googleSearch");
            }
            other @ GenAiToolDefinition::Function { .. } => {
                panic!("expected Generic, got {other:?}")
            }
        }
    }

    // ---------- Response mapping ----------

    #[test]
    fn response_minimal_with_usage() {
        let bytes = br#"{
            "candidates":[{
                "content":{"role":"model","parts":[{"text":"Tokyo"}]},
                "finishReason":"STOP",
                "index":0
            }],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":1,"totalTokenCount":11,"cachedContentTokenCount":4},
            "modelVersion":"gemini-2.5-flash-001",
            "responseId":"resp-1"
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let p = &loose.value;
        assert_eq!(opt_ok(&p.response_id), "resp-1");
        assert_eq!(opt_ok(&p.response_model), "gemini-2.5-flash-001");
        let msgs = opt_ok(&p.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(*opt_ok(&p.usage.input), 10);
        assert_eq!(*opt_ok(&p.usage.output), 1);
        assert_eq!(*opt_ok(&p.usage.cache_read), 4);
    }

    #[test]
    fn response_function_call_in_candidate() {
        let bytes = br#"{
            "candidates":[{
                "content":{"role":"model","parts":[
                    {"functionCall":{"name":"get_weather","args":{"city":"Tokyo"}}}
                ]},
                "finishReason":"STOP",
                "index":0
            }]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall {
                name, arguments, ..
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(arguments.get("city").and_then(Value::as_str), Some("Tokyo"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn response_max_tokens_maps_to_length() {
        let bytes = br#"{
            "candidates":[{
                "content":{"role":"model","parts":[{"text":"truncated"}]},
                "finishReason":"MAX_TOKENS"
            }]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Length.into());
    }

    #[test]
    fn response_safety_maps_to_content_filter() {
        let bytes = br#"{
            "candidates":[{"content":{"role":"model","parts":[]},"finishReason":"SAFETY"}]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(
            msgs[0].finish_reason,
            GenAiKnownFinishReason::ContentFilter.into()
        );
    }

    #[test]
    fn response_malformed_function_call_maps_to_error() {
        let bytes = br#"{
            "candidates":[{"content":{"role":"model","parts":[]},"finishReason":"MALFORMED_FUNCTION_CALL"}]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Error.into());
    }

    #[test]
    fn response_unknown_finish_reason_records_error() {
        let bytes = br#"{
            "candidates":[{"content":{"role":"model","parts":[]},"finishReason":"WEIRD_NEW_REASON"}]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnknownFinishReason))
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].finish_reason {
            GenAiFinishReason::Custom(s) => assert_eq!(s, "WEIRD_NEW_REASON"),
            other @ GenAiFinishReason::Known(_) => panic!("expected Custom, got {other:?}"),
        }
    }

    #[test]
    fn response_missing_finish_reason_records_missing_field() {
        let bytes = br#"{
            "candidates":[{"content":{"role":"model","parts":[]}}]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::MissingRequiredField))
        );
    }

    // ---------- Streaming aggregation ----------

    #[test]
    fn streaming_concatenates_text_across_events() {
        let bytes = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"To\"}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"kyo\"}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":1,\"totalTokenCount\":6}}\n\n";
        let loose = loose_chat_response(parse_streaming_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        match &msgs[0].parts[0] {
            GenAiPart::Text { content } => assert_eq!(content, "Tokyo"),
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(*opt_ok(&loose.value.usage.input), 5);
    }

    #[test]
    fn streaming_accumulates_function_call_across_events() {
        // Gemini ships args as cumulative-each-event; we take the latest
        // non-null value. Test that a function_call assembled across two
        // events ends up with the final args set.
        let bytes = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"get_weather\"}}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"get_weather\",\"args\":{\"city\":\"Tokyo\"}}}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n";
        let loose = loose_chat_response(parse_streaming_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall {
                name, arguments, ..
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(arguments.get("city").and_then(Value::as_str), Some("Tokyo"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_skips_done_sentinel_and_empty_events() {
        let bytes = b"data: \n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\",\"index\":0}]}\n\ndata: [DONE]\n\n";
        let loose = loose_chat_response(parse_streaming_response(bytes));
        assert!(loose.is_ok());
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn streaming_invalid_event_records_error_but_continues() {
        let bytes = b"data: {not json}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\",\"index\":0}]}\n\n";
        let loose = loose_chat_response(parse_streaming_response(bytes));
        // The good event still produced a message.
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        // The bad event recorded an InvalidJson error.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson))
        );
    }

    #[test]
    fn streaming_no_events_returns_empty() {
        let loose = loose_chat_response(parse_streaming_response(b""));
        assert!(loose.is_ok());
        assert!(loose.value.messages.is_none());
    }

    // ---------- Streaming: JSON-array variant ----------
    //
    // Without `?alt=sse`, both AI Studio and Vertex's
    // streamGenerateContent return a JSON array of partial
    // `GenerateContentResponse`s rather than SSE events. The aggregator
    // must merge those the same way as the SSE path.

    #[test]
    fn streaming_json_array_concatenates_text_across_elements() {
        let bytes = br#"[
            {"candidates":[{"content":{"role":"model","parts":[{"text":"To"}]},"index":0}]},
            {"candidates":[{"content":{"role":"model","parts":[{"text":"kyo"}]},"index":0}]},
            {"candidates":[{"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1,"totalTokenCount":6}}
        ]"#;
        let loose = loose_chat_response(parse_streaming_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        match &msgs[0].parts[0] {
            GenAiPart::Text { content } => assert_eq!(content, "Tokyo"),
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(*opt_ok(&loose.value.usage.input), 5);
    }

    #[test]
    fn streaming_json_array_with_leading_whitespace_still_detected() {
        // Sniffer must skip whitespace before the `[`.
        let bytes = b"\n  [{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\",\"index\":0}]}]";
        let loose = loose_chat_response(parse_streaming_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn streaming_json_array_malformed_outer_records_error() {
        // Outer body claims to be an array but isn't valid JSON.
        let bytes = b"[ {not json} ]";
        let loose = loose_chat_response(parse_streaming_response(bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson)),
            "expected InvalidJson, got: {:?}",
            loose.errors
        );
    }

    #[test]
    fn streaming_json_array_malformed_element_records_error_but_continues() {
        // One element is the wrong shape (a string, not an object); the
        // other is a valid partial. Element-by-element parsing should
        // keep the good one.
        let bytes = br#"[
            "not an event",
            {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP","index":0}]}
        ]"#;
        let loose = loose_chat_response(parse_streaming_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson))
        );
    }

    #[test]
    fn streaming_json_array_empty_returns_empty() {
        let loose = loose_chat_response(parse_streaming_response(b"[]"));
        assert!(loose.is_ok());
        assert!(loose.value.messages.is_none());
    }

    // ---------- Misc ----------

    #[test]
    fn role_mapping_helpers() {
        let scope = ParseErrorScope::enter();
        assert_eq!(gemini_role_to_genai("user"), GenAiKnownRole::User.into());
        assert_eq!(
            gemini_role_to_genai("model"),
            GenAiKnownRole::Assistant.into()
        );
        gemini_role_to_genai("");
        gemini_role_to_genai("system");
        let errors = scope.drain();
        assert!(matches!(
            errors[0].kind,
            ParseErrorKind::MissingRequiredField
        ));
        assert!(matches!(errors[1].kind, ParseErrorKind::UnknownRole));
    }

    #[test]
    fn modality_helper_classifies_mime_types() {
        assert_eq!(
            modality_for_mime(Some("image/jpeg")),
            GenAiKnownModality::Image.into()
        );
        assert_eq!(
            modality_for_mime(Some("audio/mp3")),
            GenAiKnownModality::Audio.into()
        );
        assert_eq!(
            modality_for_mime(Some("video/mp4")),
            GenAiKnownModality::Video.into()
        );
        match modality_for_mime(Some("text/plain")) {
            GenAiModality::Custom(s) => assert_eq!(s, "text"),
            other @ GenAiModality::Known(_) => panic!("expected Custom('text'), got {other:?}"),
        }
        match modality_for_mime(None) {
            GenAiModality::Custom(s) => assert_eq!(s, "unknown"),
            other @ GenAiModality::Known(_) => panic!("expected Custom('unknown'), got {other:?}"),
        }
    }
}
