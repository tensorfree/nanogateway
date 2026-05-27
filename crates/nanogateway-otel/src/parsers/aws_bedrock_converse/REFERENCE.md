# AWS Bedrock Converse — Wire Format Quick Reference

This file is a flat reference for what the parser maps to/from. The
authoritative source is AWS's REST docs, linked inline. Cross-reference
with `types.rs` (the typed wire mirror) and `mod.rs` (the
typed-mirror → OTel-`{Request,Response}Parts` mapping).

## Endpoints

| Method | Path | Wire (request) | Wire (response) | Streaming |
|---|---|---|---|---|
| `POST` | `/model/{modelId}/converse` | JSON | JSON | no |
| `POST` | `/model/{modelId}/converse-stream` | JSON | `application/vnd.amazon.eventstream` (binary frames) | yes |

- [`Converse` REST reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html)
- [`ConverseStream` REST reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html)

The `{modelId}` lives in the URL path. The body has **no** `model`
field — consequently `RequestParts.model` is `None` and must be inferred
from the URL by the routing layer (see `genai_attrs.rs`). Authentication
uses AWS SigV4 over the standard `Authorization` header; not visible to
the parser.

Request bodies of `Converse` and `ConverseStream` are byte-identical;
the same `parse_request` handles both. **Response parsing**:

- `Converse` → JSON, parsed by `parse_response`.
- `ConverseStream` → binary event-stream, parsed by
  `parse_streaming_response`. The decoder in `eventstream.rs` handles
  the AWS framing (prelude + CRC + headers + payload + CRC); the
  aggregator state machine in `mod.rs` runs the per-event JSON
  payloads and materializes them into a synthetic
  `BedrockConverseResponse` so the existing `IntoGenAi<ResponseParts>`
  does the actual OTel mapping.

## Request body

[Full reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html#API_runtime_Converse_RequestBody).

```jsonc
{
  "messages": [                              // required, conversation turns
    {
      "role": "user" | "assistant",
      "content": [ ContentBlock, ... ]       // see §ContentBlock below
    }
  ],
  "system": [                                // optional, system content blocks
    { "text": "..." }                        //   guardContent / cachePoint also legal
  ],
  "inferenceConfig": {                       // optional sampling
    "maxTokens": 1024,
    "temperature": 0.5,
    "topP": 0.95,
    "stopSequences": ["END"]
  },
  "toolConfig": {                            // optional
    "tools": [ Tool, ... ],                  //   each Tool: {toolSpec} OR {cachePoint}
    "toolChoice": { "auto": {} }             //   { auto: {} } | { any: {} } | { tool: {name} } | { none: {} }
  },
  "requestMetadata": {                       // optional string→string map
    "env": "prod",
    "tenant": "acme"
  },
  "additionalModelRequestFields": { ... },   // optional, model-specific extras
                                             //   (e.g. top_k for Anthropic);
                                             //   not surfaced — see `types.rs`
  "guardrailConfig": { ... },                // optional, not parsed
  "promptVariables": { ... },                // optional, not parsed
  "performanceConfig": { ... },              // optional, not parsed
  "serviceTier": { ... }                     // optional, not parsed
}
```

## `ContentBlock` — the polymorphic block

[Reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ContentBlock.html).

Bedrock has **no `type` discriminator**. The first present key names
the block. The parser dispatches on field presence in this order; ties
go to text:

| Field present | Wire shape | → `GenAiPart` |
|---|---|---|
| `text` | `{"text": "..."}` | `Text { content }` |
| `image` | `{"image": {"format": "png|jpeg|gif|webp", "source": Source}}` | `Blob` or `Uri` (per Source) |
| `document` | `{"document": {"format": "pdf|csv|...", "name": "...", "source": Source}}` | `Blob` or `Uri` |
| `toolUse` | `{"toolUse": {"toolUseId": "...", "name": "...", "input": {...}}}` | `ToolCall { id, name, arguments }` |
| `toolResult` | `{"toolResult": {"toolUseId": "...", "content": [...], "status": "success|error"}}` | `ToolCallResponse { id, response }` — `status` dropped |
| `reasoningContent` | `{"reasoningContent": {"reasoningText": {"text": "..."}}}` or `{"reasoningContent": {"redactedContent": "..."}}` | `Reasoning { content }` — `signature` and `redactedContent` bytes dropped |
| `video` / `guardContent` / `cachePoint` | recognized but unmapped | `NanogatewayUnknown { content }` (no error) |
| anything else | unrecognized | `NanogatewayUnknown { content }` + `ParseErrorKind::UnexpectedShape` |

### Source union (image / document)

```jsonc
{ "bytes": "<base64>" }                      // inline payload — preferred
// OR
{ "s3Location": { "uri": "s3://...", "bucketOwner": "..." } }
```

`bytes` wins precedence when both are set (defensive against malformed
clients). Document format maps to a standard MIME (`pdf → application/pdf`,
`csv → text/csv`, etc.) or falls back to `application/{format}`.

### Tool input schema

```jsonc
{ "toolSpec": { "name": "...", "description": "...", "inputSchema": Schema } }
```

`Schema` is `{json: <JSON Schema>}` (common) OR `{content: <JSON Schema>}`
(rarer); the parser prefers `json` and falls back to `content`.

## Response body — `Converse` (non-streaming)

[Full reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html#API_runtime_Converse_ResponseElements).

```jsonc
{
  "output": {
    "message": {                             // Bedrock returns ONE message per response
      "role": "assistant",
      "content": [ ContentBlock, ... ]       // same shape as request
    }
  },
  "stopReason": "end_turn",                  // see §stopReason
  "usage": {
    "inputTokens": 30,
    "outputTokens": 628,
    "totalTokens": 658,                      // = input + output; not surfaced (derivable)
    "cacheReadInputTokens": 12,              // optional — Anthropic-on-Bedrock cache reads
    "cacheWriteInputTokens": 5               // optional — cache writes
  },
  "metrics": { "latencyMs": 1275 },          // not surfaced (OTel SDK measures span duration)
  "additionalModelResponseFields": { ... },  // optional, not parsed
  "trace": { ... },                          // guardrail trace, not parsed
  "performanceConfig": { ... },              // not parsed
  "serviceTier": { ... }                     // not parsed
}
```

### `stopReason` → `GenAiFinishReason`

[Reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html#bedrock-runtime_Converse-response-stopReason).

| Wire value | → `GenAiKnownFinishReason` |
|---|---|
| `end_turn` | `Stop` |
| `stop_sequence` | `Stop` |
| `max_tokens` | `Length` |
| `model_context_window_exceeded` | `Length` |
| `tool_use` | `ToolCall` |
| `content_filtered` | `ContentFilter` |
| `guardrail_intervened` | `ContentFilter` |
| `malformed_model_output` | `Error` |
| `malformed_tool_use` | `Error` |
| (any other) | `Custom(<string>)` + `ParseErrorKind::UnknownFinishReason` |
| (missing on success response) | `Stop` (defaulted) + `ParseErrorKind::MissingRequiredField` |

## `GenAi*` mapping summary

[`IntoGenAi<RequestParts>` in mod.rs]:

| Bedrock field | `RequestParts` / `ChatCompletionRequestParts` slot |
|---|---|
| `messages[*]` | `messages: Vec<GenAiInputMessage>` |
| `system[*]` | `system_instructions: Vec<GenAiPart>` (text-only in practice) |
| `inferenceConfig.maxTokens` | `sampling.max_tokens` |
| `inferenceConfig.temperature` | `sampling.temperature` |
| `inferenceConfig.topP` | `sampling.top_p` |
| `inferenceConfig.stopSequences` | `stop_sequences` |
| `toolConfig.tools[*].toolSpec` | `tool_definitions: Vec<GenAiToolDefinition::Function>` |
| `toolConfig.tools[*]` (other) | `tool_definitions: Vec<GenAiToolDefinition::Generic>` (preserves `cachePoint` etc.) |
| `toolConfig.toolChoice` | `tool_choice: Value` (verbatim) |
| `requestMetadata` | `request_metadata: Value` (verbatim) |
| (no body `model`) | `model: None` (URL routing carries the modelId) |
| (no `stream` field) | `stream: None` (URL chooses streaming) |
| (no `seed` / `n` / `response_format`) | `seed`, `choice_count`, `output_type` all `None` |

[`IntoGenAi<ResponseParts>` in mod.rs]:

| Bedrock field | `ResponseParts` / `ChatCompletionResponseParts` slot |
|---|---|
| `output.message.role` + `output.message.content` | `messages: Vec<GenAiOutputMessage>` (always length 1) |
| `stopReason` | `finish_reasons: Vec<GenAiFinishReason>` (always length 1). Surfaces even when `output` is absent (e.g. guardrail-blocked response) |
| `usage.inputTokens` | `usage.input` |
| `usage.outputTokens` | `usage.output` |
| `usage.cacheReadInputTokens` | `usage.cache_read` |
| `usage.cacheWriteInputTokens` | `usage.cache_creation` |
| (no response `id`) | `response_id: None` (AWS uses `x-amzn-RequestId` header — not surfaced by this parser) |
| (no response `model`) | `response_model: None` (modelId is on the request URL) |

## `ConverseStream` event types

[Reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html).

The wire format is AWS event-stream binary frames (`application/vnd.amazon.eventstream`),
**not** SSE. Each frame contains a prelude (12 bytes), header section,
JSON payload, and trailing CRC. The `:event-type` header names the event:

| `:event-type` | Payload | Aggregation |
|---|---|---|
| `messageStart` | `{role}` | initialize output message |
| `contentBlockStart` | `{contentBlockIndex, start: {toolUse: {toolUseId, name}}}` | open block at index |
| `contentBlockDelta` | `{contentBlockIndex, delta: {text \| toolUse: {input} \| reasoningContent}}` | concat text / tool args / reasoning |
| `contentBlockStop` | `{contentBlockIndex}` | close block at index |
| `messageStop` | `{stopReason, additionalModelResponseFields}` | set stop_reason |
| `metadata` | `{usage, metrics, trace, ...}` | final usage |
| `internalServerException` / `modelStreamErrorException` / `throttlingException` / `validationException` / `serviceUnavailableException` | `{message}` | record error |

The aggregator state machine mirrors Anthropic's streaming aggregator
(`BlockAcc` keyed by `contentBlockIndex`, text / tool-args / reasoning
concatenation, last-wins for stopReason and usage). Materializing the
aggregated state into a synthetic `BedrockConverseResponse` lets the
existing `IntoGenAi<ResponseParts>` do the OTel mapping in one place.

The binary frame decoding is delegated to
[`aws_smithy_eventstream::frame::MessageFrameDecoder`] — the AWS SDK
already validates the prelude / message CRCs and length-skips
non-string header types. `eventstream.rs` is a thin adapter that
projects each decoded `Message` to the string headers + payload bytes
the aggregator actually reads, and surfaces truncated tails / non-
string headers as parse errors.
