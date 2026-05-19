# Managed-agent APIs vs. nanogateway

**Issue:** [#137](https://github.com/tensorzero/nanogateway/issues/137). **Scope (per Viraj):** Claude Managed Agents + OpenAI to start with.

## Verdict

**Nothing in nanogateway's design blocks managed-agent support.** Transparent proxying works today for both providers. Deep observability — including per-LLM-call token usage — is buildable from data already flowing through the proxy, but the parsers don't exist yet. **Don't block release.**

## Experimental setup

Three Python scripts in this directory drive real Anthropic Managed Agents and OpenAI Assistants v2 sessions, each accepting `--base-url` so the same run can target the vendor directly or `http://localhost:3000/v1/proxy/<provider>` through nanogateway:

- `smoke.py` — Anthropic Managed Agents end-to-end (create agent → environment → session → stream events).
- `openai_assistants_smoke.py` — OpenAI Assistants v2 end-to-end (create assistant → thread → message → stream run events).
- `openai_responses_smoke.py` — OpenAI Responses API with the server-side `web_search` tool (the agentic-Responses path OpenAI is migrating customers to).

Two additional `inspect_*.py` scripts re-run the same flows but dump every SSE event payload + the post-run state objects in full, plus a recursive search for any field containing `token` / `usage` / `cost`. Captured outputs in `traces/`.

All runs done against a `main`-built nanogateway with OTel pointed at a local Phoenix viewer; spans pulled back via Phoenix's REST API for the per-URL accounting below.

## What works today

| | Direct to vendor | Through nanogateway |
|---|---|---|
| Anthropic Managed Agents — task duration | 10.4 s | 10.5 s |
| Anthropic Managed Agents — distinct SSE event types | 11 | 11 (identical set) |
| OpenAI Assistants — task duration | 4.7 s | 3.4 s |
| OpenAI Assistants — distinct SSE event types | 11 | 11 (identical set) |
| OpenAI Responses + `web_search` — task duration | 5.9 s | 8.3 s |
| OpenAI Responses + `web_search` — distinct SSE event types | 12 | 12 (identical set) |

All tasks completed correctly through nanogateway with the same SSE event taxonomy as direct. Latency variance within noise.

## What's missing today

For every managed-agent request, nanogateway produces a SERVER-kind span with HTTP-level attributes (method, route, status, URL path, UA) — but **zero `gen_ai.*` semantic-convention attributes**. The parser dispatch in `nanogateway-otel::parsers` only matches `/v1/messages` (Anthropic) and `/v1/chat/completions` (OpenAI); managed-agent URLs go unparsed.

Verified across 16+ requests across both providers in the through-gateway runs: spans land, but they're observationally bare.

## The hard rule

The vendor's harness makes its model calls inside the vendor's private network. nanogateway can never intercept those — they don't cross the wire to the gateway. This is structural, not a configuration we missed.

| Anthropic product | Where the agent loop runs | Can the gateway intercept model calls? |
|---|---|---|
| Claude Code / Agent SDK / Desktop / Cowork | Your machine | ✅ via `ANTHROPIC_BASE_URL` / "Configure Third-Party Inference" UI |
| Claude Managed Agents | Anthropic's cloud | ❌ no hook exposed |

Anthropic's [secure-deployment guide](https://code.claude.com/docs/en/agent-sdk/secure-deployment) documents `ANTHROPIC_BASE_URL` for "Claude Code and the Agent SDK" specifically; Managed Agents is conspicuously absent. Self-hosted sandboxes (which I checked) move tool execution onto operator infrastructure but **keep orchestration — and therefore Claude calls — on Anthropic's side**, so they don't help here either.

## What's reachable from the control plane

The unreachable model calls don't leave us blind. Both vendors stream rich data into the SSE event stream and the session/run resource — including full per-LLM-call token usage — which the gateway already forwards verbatim.

### Anthropic Managed Agents (verified — see `traces/anthropic_fibonacci_events.txt`)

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
| Per-LLM-call sub-spans | `span.model_request_start` / `span.model_request_end` event pairs (Anthropic deliberately emits these as OTel-span markers) |

Sample real `span.model_request_end` event from the Fibonacci run:
```json
{
  "type": "span.model_request_end",
  "model_request_start_id": "sevt_013ZVtqCFrErTTqtZU911qoL",
  "is_error": false,
  "model_usage": {
    "input_tokens": 10, "output_tokens": 264,
    "cache_creation_input_tokens": 367, "cache_read_input_tokens": 5023,
    "speed": null
  }
}
```

### OpenAI Assistants v2 (verified — see `traces/openai_assistants_events.txt`)

| `gen_ai.*` attribute | Source field on the wire |
|---|---|
| `request.model`, `system_instructions`, `tools` | Assistant definition (`POST /v1/assistants` body) |
| `conversation.id` | Thread ID |
| `input.messages` | `thread.message.created` events (user role) |
| `output.messages` | `thread.message.completed` events (assistant role) |
| Tool-call records | `thread.run.step.created` / `completed` events with `step_details.tool_calls` |
| `usage.input_tokens` / `output_tokens` per LLM call | `thread.run.step.completed.data.usage.{prompt_tokens,completion_tokens}` |
| Reasoning tokens per call | `…usage.completion_tokens_details.reasoning_tokens` |
| Cached input tokens per call | `…usage.prompt_token_details.cached_tokens` |
| Aggregate run totals | `Run.usage.{prompt_tokens,completion_tokens,total_tokens}` |

Sample real `thread.run.step.completed` event:
```json
{
  "event": "thread.run.step.completed",
  "data": {
    "step_details": {"type": "message_creation", "message_creation": {...}},
    "usage": {
      "prompt_tokens": 49, "completion_tokens": 10, "total_tokens": 59,
      "prompt_token_details": {"cached_tokens": 0},
      "completion_tokens_details": {"reasoning_tokens": 0}
    }
  }
}
```

What's genuinely lost for both: pre-collation model output deltas (the vendor streams completions to the client only after their own collation step). Everything operationally useful — token counts, model names, system prompts, tool calls + results, messages, stop reasons — is on the wire.

## What the parser work looks like

Concretely, to ship managed-agent instrumentation in nanogateway:

1. **New `SpecialRoute` variants** for ~5 endpoints per provider. Each request parser is small — pull `model` / `system` / `tools` / message content out of a JSON body. **~1 day per provider.**
2. **One streaming parser per provider** consuming the SSE event stream and aggregating events into a single `gen_ai.*`-decorated span. Comparable to the Bedrock ConverseStream parser shipped earlier this month, but with a different (and richer) event vocabulary. **~1 week per provider.**
3. **Cross-request span correlation**, so spans on `POST /v1/agents`, `POST /v1/sessions`, and `POST /v1/sessions/{id}/events` link back to the logical session. Today's `one HTTP request → one span` model needs a session-aware extension. Touches the proxy core. **Smaller than (2) but disruptive.**

Estimated total: **1–2 engineer-weeks per provider** for full coverage.

## Recommendation

Ship today's transparent-proxy behavior. **File a follow-up** to add streaming parsers for **Anthropic Managed Agents when it leaves beta** (`managed-agents-2026-04-01`). **Skip OpenAI Assistants** — OpenAI has deprecated it in favor of the Responses API, and the SDK emits a `DeprecationWarning` on every call; the right OpenAI investment is to verify the existing `openai_v1_responses` parser handles the agentic-Responses path (`tools=[{"type": "web_search"}]`, etc.) — separable task.

Three reasons to defer rather than build now:

1. **API stability** — Managed Agents event taxonomy may change before GA; parsers against a moving target will need rework.
2. **OTel spec stability** — the GenAI semantic conventions don't yet have stable attributes for stateful agent sessions, per-call sub-spans within a session, or tool-result events. Names shipped now would likely need re-aligning.
3. **ROI vs. immediate priorities** — for the launch surface, the model-API parsers (already shipping) cover the bulk of customer traffic.

## Side-validations

The experiment incidentally confirmed three properties that were assumptions, not contractual guarantees:

- SSE byte stream survives the proxy unchanged across 22+ distinct event types across two providers.
- The `/v1/proxy/{provider}/...` prefix introduced in #205 composes with arbitrary downstream paths.
- Beta headers (`anthropic-beta`, `OpenAI-Beta`) pass through unchanged — both managed-agent APIs require them.

Worth pinning in a small regression-test follow-up.
