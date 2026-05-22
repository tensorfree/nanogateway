"""xAI Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner xai_chat_simple` from the
otel-exact-match harness in `tests/e2e/otel_exact_match.rs`. The runner
passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the OpenAI SDK
appends `/chat/completions` itself.

xAI publishes both a native `xai-sdk` and an OpenAI-compatible REST API
at `https://api.x.ai/v1` (https://docs.x.ai/developers/quickstart). The
native `xai-sdk` uses gRPC over HTTP/2, which the gateway — an HTTP/1.1
reverse proxy that dispatches on URL paths — cannot route. So we use
the `openai` SDK pointed at xAI's OpenAI-compatible endpoint, the same
pattern as the Baseten and OpenRouter tests.
"""

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    # `grok-4.20-0309-non-reasoning` is xAI's current non-reasoning
    # production model. Its reasoning sibling routes through an internal
    # CoT step whose `reasoning_tokens` swings between runs even at T=0,
    # fatal for an exact-match assertion.
    DEFAULT_MODEL = "grok-4.20-0309-non-reasoning"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=64,
        )
        if not response.choices:
            raise RuntimeError("no choices in response")
        return response.choices[0].message.content or ""
