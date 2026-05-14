# Gemini / Google AI Studio — Wire Format Quick Reference

This file is a flat reference for what the parser maps to/from. The
authoritative source is Google's REST docs, linked inline. Cross-reference
with `types.rs` (the typed wire mirror) and `mod.rs` (the
typed-mirror → OTel-`{Request,Response}Parts` mapping).

## Endpoints

| Method | Path | Wire | Streaming |
|---|---|---|---|
| `POST` | `/v1beta/models/{model}:generateContent` | JSON body, JSON response | no |
| `POST` | `/v1beta/models/{model}:streamGenerateContent?alt=sse` | JSON body, SSE response | yes |

- [`generateContent` REST reference](https://ai.google.dev/api/generate-content)
- [`streamGenerateContent` REST reference](https://ai.google.dev/api/generate-content#method:-models.streamgeneratecontent)

The `{model}` lives in the URL path. The body has **no** `model` field
— consequently `RequestParts.model` is `None` for Gemini and must be
inferred from the URL by the routing layer (see `genai_attrs.rs`).

## Request body

[Full reference](https://ai.google.dev/api/generate-content#request-body).

```jsonc
{
  "contents": [                              // required, list of turns
    {
      "role": "user" | "model",              // user input vs. model reply
      "parts": [ Part, ... ]                 // see §Part below
    }
  ],
  "systemInstruction": {                     // optional, single Content
    "parts": [ {"text": "..."} ]             //   role is ignored
  },
  "tools": [                                 // optional
    {
      "functionDeclarations": [
        {
          "name": "...",
          "description": "...",
          "parameters": { ... }              // JSON Schema
        }
      ],
      "googleSearch": {},                    // built-in markers
      "codeExecution": {}                    //   (any extra key)
    }
  ],
  "toolConfig": {                            // optional, controls tool use
    "functionCallingConfig": {
      "mode": "AUTO" | "ANY" | "NONE",
      "allowedFunctionNames": ["..."]
    }
  },
  "safetySettings": [ ... ],                 // optional, per-category thresholds
  "generationConfig": {                      // optional, see §GenerationConfig
    "temperature": 0.5,
    "topP": 0.95,
    "topK": 40,
    "candidateCount": 1,
    "maxOutputTokens": 1024,
    "stopSequences": ["END"],
    "responseMimeType": "application/json",
    "responseSchema": { ... },               // JSON Schema for structured output
    "thinkingConfig": {
      "thinkingBudget": 512,
      "includeThoughts": true
    }
  },
  "cachedContent": "cachedContents/abc..."   // optional, reference id
}
```

## `Part` — the polymorphic content block

[Reference](https://ai.google.dev/api/caching#Part). Exactly one of the
following fields is populated per Part; the parser dispatches on which.

| Field | Shape | Maps to `GenAiPart` |
|---|---|---|
| `text` | `"string"` | `Text { content }` (or `Reasoning { content }` if `thought: true`) |
| `inlineData` | `{ mimeType, data: <base64> }` | `Blob { modality, mime_type, content }` |
| `fileData` | `{ mimeType, fileUri }` | `Uri { modality, mime_type, uri }` |
| `functionCall` | `{ name, args: <object> }` | `ToolCall { id: None, name, arguments }` |
| `functionResponse` | `{ name, response: <object> }` | `ToolCallResponse { id: None, response }` |
| `thought: true` + `text` | reasoning content (extended thinking) | `Reasoning { content }` |
| _(none recognized)_ | — | `NanogatewayUnknown { content: extras }` + `UnknownContentBlock` error |

**Modality** for `Blob` / `Uri` parts is derived from MIME prefix:
- `image/*` → `Image`
- `audio/*` → `Audio`
- `video/*` → `Video`
- `text/*` or `application/json` → `Custom("text")`
- anything else / missing → `Custom("unknown")`

**Tool-call IDs**: Gemini does not assign IDs to tool calls. We set
`id: None` for both `ToolCall` and `ToolCallResponse` parts.

## `GenerationConfig` → `SamplingParams` + RequestParts fields

[Reference](https://ai.google.dev/api/generate-content#GenerationConfig).

| Gemini field | Type | OTel slot |
|---|---|---|
| `temperature` | `f64` | `SamplingParams.temperature` |
| `topP` | `f64` | `SamplingParams.top_p` |
| `topK` | `i64` | `SamplingParams.top_k` (cast to `f64`) |
| `maxOutputTokens` | `i64` | `SamplingParams.max_tokens` |
| `candidateCount` | `i64` | `RequestParts.choice_count` (`try_from` to `u32`) |
| `stopSequences` | `Vec<String>` | `RequestParts.stop_sequences` |
| `responseMimeType` | `String` | `RequestParts.output_type` |
| `responseSchema` | JSON | `RequestParts.request_metadata.response_schema` |
| `thinkingConfig` | JSON | `RequestParts.reasoning` |

Gemini has **no** frequency / presence penalties — those `SamplingParams`
fields are always `None`.

`cachedContent` and `safetySettings` are also surfaced under
`RequestParts.request_metadata` for forward compatibility with the OTel
GenAI spec, which doesn't have first-class slots for them.

## Response body

[Reference](https://ai.google.dev/api/generate-content#response-body).

```jsonc
{
  "candidates": [
    {
      "content": {
        "role": "model",
        "parts": [ Part, ... ]
      },
      "finishReason": "STOP",                // see §FinishReason
      "index": 0,
      "safetyRatings": [ ... ],
      "groundingMetadata": { ... },
      "tokenCount": 6                        // per-candidate; usually omit, see usageMetadata
    }
  ],
  "usageMetadata": {                         // see §UsageMetadata
    "promptTokenCount": 9,
    "candidatesTokenCount": 6,
    "totalTokenCount": 15,
    "cachedContentTokenCount": 4,
    "thoughtsTokenCount": 12,
    "toolUsePromptTokenCount": 0
  },
  "modelVersion": "gemini-2.5-flash-001",
  "responseId": "resp_xyz"
}
```

## `FinishReason` enum mapping

[Reference](https://ai.google.dev/api/generate-content#FinishReason).

| Gemini value | GenAi value | OTel `finish_reasons` string |
|---|---|---|
| `STOP` / `FINISH_REASON_STOP` | `Stop` | `"stop"` |
| `MAX_TOKENS` | `Length` | `"length"` |
| `SAFETY` | `ContentFilter` | `"content_filter"` |
| `RECITATION` | `ContentFilter` | `"content_filter"` |
| `BLOCKLIST` | `ContentFilter` | `"content_filter"` |
| `PROHIBITED_CONTENT` | `ContentFilter` | `"content_filter"` |
| `SPII` | `ContentFilter` | `"content_filter"` |
| `LANGUAGE` | `Custom("LANGUAGE")` | `"LANGUAGE"` + `UnknownFinishReason` error |
| `MALFORMED_FUNCTION_CALL` | `Error` | `"error"` |
| `OTHER` | `Custom("OTHER")` | `"OTHER"` + `UnknownFinishReason` error |
| `FINISH_REASON_UNSPECIFIED` | `Custom("")` | `""` + `MissingRequiredField` error |
| (missing field) | `Custom("")` | `""` + `MissingRequiredField` error |
| (any other) | `Custom(value)` | `value` + `UnknownFinishReason` error |

**Note:** `LANGUAGE` and `OTHER` fall through to `Custom` with an
`UnknownFinishReason` error rather than being mapped — the OTel GenAI
spec doesn't have a clean target for them. Add explicit arms here if a
better mapping is identified.

## `UsageMetadata` → `TokenUsage` mapping

[Reference](https://ai.google.dev/api/generate-content#UsageMetadata).

| Gemini field | OTel field | Notes |
|---|---|---|
| `promptTokenCount` | `TokenUsage.input` | |
| `candidatesTokenCount` | `TokenUsage.output` | |
| `cachedContentTokenCount` | `TokenUsage.cache_read` | sub-count of `input` per OTel spec |
| `thoughtsTokenCount` | _(unmapped)_ | no first-class OTel slot; surfaces in raw JSON only |
| `toolUsePromptTokenCount` | _(unmapped)_ | same |
| `totalTokenCount` | _(derived)_ | OTel spec computes it; we don't carry it explicitly |

`cache_creation` is always `None` for Gemini — Gemini's cache is
created out-of-band via the [`cachedContents`](https://ai.google.dev/api/caching)
API rather than during a `generateContent` call, so there's no
write-amount to report.

## Streaming format

Each SSE event's `data:` is a **partial `GenerateContentResponse`** —
no named event types, no explicit block lifecycle. Example three-event
stream:

```
data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Tok"}]},"index":0}]}

data: {"candidates":[{"content":{"role":"model","parts":[{"text":"yo"}]},"index":0}]}

data: {"candidates":[{"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1,"totalTokenCount":6}}
```

**Aggregator semantics** (see `StreamAcc::merge`):

- **Per candidate index** (`BTreeMap<i64, CandidateAcc>` preserves order):
  - **Role**: take the first non-empty value.
  - **Parts** (per position in `parts[]`): for text, concatenate `text` across events. For `functionCall`, accumulate `name` first-non-empty and `args` latest-non-null (Gemini ships cumulative args, not deltas). For other variants, latest-wins.
  - **finishReason**: latest non-empty.
  - **safetyRatings**, **groundingMetadata**, **tokenCount**: latest non-empty.
- **usageMetadata**: per-field latest-non-empty (across events).
- **modelVersion** / **responseId**: first non-empty.

After aggregation the merged `GeminiGenerateContentResponse` is fed back
through the non-streaming `IntoGenAi<ResponseParts>` impl so the OTel
mapping logic lives in one place.

**Defensive parsing:**
- Empty `data:` payloads → skipped.
- `data: [DONE]` (not standard Gemini, but some proxies inject it) → skipped.
- Malformed JSON in a `data:` line → `InvalidJson` error pushed; aggregation continues with other events.

## OTel operation name

Gemini's `generateContent` endpoint maps to:

- `gen_ai.operation.name = "generate_content"` (per
  [OTel GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/));
  distinct from OpenAI / Anthropic's `chat` operation.

This mapping lives in `genai_attrs::operation_name_for`, not in this
parser.

## Things this parser does NOT do today

- **Multi-candidate response models for `candidateCount > 1`**: the
  aggregator correctly handles multiple candidates (`BTreeMap<i64, _>`),
  but the test corpus and live API behavior overwhelmingly use
  `candidateCount: 1`. Multi-candidate is structurally supported but not
  exercised in tests.
- **Grounding-attribution surface**: `groundingMetadata` is preserved on
  the typed wire mirror but not lifted into a typed OTel attribute.
  Stored as raw `Value` for now.
- **`toolUsePromptTokenCount` / `thoughtsTokenCount` are unmapped**:
  OTel GenAI doesn't have semantic slots for these. They're parsed and
  discarded.
- **`cachedContents` API**: cache *creation* (the separate `cachedContents`
  endpoint) is not in this parser's scope; we only handle the
  `cachedContent` reference field on `generateContent` requests.
