# Managed-agent APIs vs. nanogateway

**Issue:** [#137](https://github.com/tensorzero/nanogateway/issues/137). **Scope:** Claude Managed Agents + OpenAI Assistants.

## Verdict

**Nothing in the gateway's design blocks managed-agent support.** Transparent proxying works today across both providers. Deep observability — **including per-LLM-call token usage on both providers** — is buildable from data already flowing through the proxy. The instrumentation isn't built yet. **Don't block release.**

## What works today

Both Anthropic Managed Agents and OpenAI Assistants v2 proxy end-to-end through nanogateway with no code changes. Same latency, identical event streams, tasks complete correctly.

## What's missing today

Zero `gen_ai.*` OTel attributes on managed-agent spans. The parser dispatch only matches `/v1/messages` and `/v1/chat/completions`; managed-agent URLs go unparsed.

## The hard rule

The model calls inside the vendor's harness happen on the vendor's network. nanogateway **cannot** intercept them — this is by design for vendor-hosted agent loops.

| Anthropic product | Where loop runs | Can the gateway intercept model calls? |
|---|---|---|
| Claude Code / Agent SDK / Desktop / Cowork | Your machine | ✅ via `ANTHROPIC_BASE_URL` / UI |
| Claude Managed Agents | Anthropic's cloud | ❌ no hook exposed |

## What's reachable from the control plane (verified empirically, both providers)

Both vendors stream rich data into the SSE event stream and the session/run resource — including full per-call token usage.

### Anthropic Managed Agents

| `gen_ai.*` attribute | Source field on the wire |
|---|---|
| `request.model`, `system_instructions`, `tools` | Agent definition (`POST /v1/agents` body) |
| `conversation.id` | Session ID |
| `input.messages` | `user.message` events |
| `output.messages` | `agent.message` events |
| Tool-call records | `agent.tool_use` + `agent.tool_result` events |
| `usage.input_tokens` / `output_tokens` per LLM call | `span.model_request_end.model_usage.{input_tokens,output_tokens}` |
| `usage.cache_read.input_tokens` per call | `span.model_request_end.model_usage.cache_read_input_tokens` |
| Cache-creation tokens per call | `span.model_request_end.model_usage.cache_creation_input_tokens` |
| Aggregate session totals | `Session.usage.{input_tokens,output_tokens,cache_read_input_tokens,cache_creation.*}` |

### OpenAI Assistants v2

| `gen_ai.*` attribute | Source field on the wire |
|---|---|
| `request.model`, `system_instructions`, `tools` | Assistant definition (`POST /v1/assistants` body) |
| `conversation.id` | Thread ID |
| `input.messages` | `thread.message.created` events (user role) |
| `output.messages` | `thread.message.completed` events (assistant role) |
| Tool-call records | `thread.run.step.created`/`completed` with `step_details.tool_calls` |
| `usage.input_tokens` / `output_tokens` per LLM call | `thread.run.step.completed.data.usage.{prompt_tokens,completion_tokens}` |
| Reasoning tokens per call | `…usage.completion_tokens_details.reasoning_tokens` |
| Cached input tokens per call | `…usage.prompt_token_details.cached_tokens` |
| Aggregate run totals | `Run.usage.{prompt_tokens,completion_tokens,total_tokens}` |

What's lost on both: pre-collation model output deltas (vendor streams to client only after collation). Everything operationally useful is present.

## Recommendation

Ship today's transparent-proxy behavior. File a follow-up to add streaming parsers for **Anthropic Managed Agents** when it leaves beta (`managed-agents-2026-04-01`). Scope: same shape as the Bedrock ConverseStream parser shipped earlier (~1-2 engineer-weeks). **Skip OpenAI Assistants** — OpenAI has deprecated it in favor of the Responses API; building parsers for an end-of-life product is poor ROI. Verify the existing `openai_v1_responses` parser covers agentic Responses (`tools=[{"type":"web_search"}]` etc.) as a separate task.

## Side-validations

The experiment incidentally confirmed three properties that were assumptions, not contractual guarantees:

- SSE byte stream survives the proxy unchanged across 22+ distinct event types.
- The `/v1/proxy/{provider}/...` prefix composes with arbitrary downstream paths.
- Beta headers (`anthropic-beta`, `OpenAI-Beta`) pass through unchanged.
