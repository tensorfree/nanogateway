# Managed-agent APIs validation (issue #137)

Validation exercise for #137: confirm nanogateway's design supports
managed-agent APIs (Claude Managed Agents + OpenAI Assistants) before
release.

## Files

- **`findings.md`** — the deliverable doc. Verdict, per-provider capability matrix, recommendation.
- **`smoke.py`** — Anthropic Claude Managed Agents end-to-end smoke test (create agent → environment → session → stream events).
- **`openai_assistants_smoke.py`** — OpenAI Assistants v2 end-to-end smoke test (create assistant → thread → message → stream run events).
- **`openai_responses_smoke.py`** — OpenAI Responses API with `web_search` server-side tool (the agentic-Responses path).
- **`inspect_anthropic.py`** — Anthropic version that dumps every event payload + post-run Session resource + searches for token/usage fields. Used to populate the per-provider capability matrix in `findings.md`.
- **`inspect_openai_assistants.py`** — Same shape for OpenAI Assistants (every event payload + post-run Run / Thread / RunStep + token/usage search).
- **`traces/anthropic_fibonacci_events.txt`** — Captured output of a real Anthropic Managed Agents Fibonacci run through nanogateway: 18 events, full JSON each, plus the post-run Session resource. Empirical backing for the Anthropic half of the capability matrix.
- **`traces/openai_assistants_events.txt`** — Captured output of a real OpenAI Assistants run with full event/Run/RunStep payload dumps. Empirical backing for the OpenAI half.

## How to re-run the experiments

Both scripts accept `--base-url` so they can target the vendor directly
or proxy through a local nanogateway.

```sh
# Anthropic, direct
set -a && source ~/Development/.env && set +a
dev/.venv/bin/python design/managed-agents-validation/smoke.py

# Anthropic, through gateway (gateway must be running on :3000)
dev/.venv/bin/python design/managed-agents-validation/smoke.py \
  --base-url http://localhost:3000/v1/proxy/anthropic

# OpenAI, direct
dev/.venv/bin/python design/managed-agents-validation/openai_assistants_smoke.py

# OpenAI, through gateway
dev/.venv/bin/python design/managed-agents-validation/openai_assistants_smoke.py \
  --base-url http://localhost:3000/v1/proxy/openai/v1
```

Each smoke run costs a few cents (one managed-agent session each). The
default prompts finish in seconds.
