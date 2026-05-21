"""Fireworks Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner fireworks_chat_simple` from the
otel-exact-match harness. The runner passes the gateway base URL via
`NANOGATEWAY_BASE_URL`; when `base_url` is set, the Fireworks SDK
appends `/v1/chat/completions` (the `inference/` prefix is part of the
override, not added by the SDK like in the default
`api.fireworks.ai/inference/v1/chat/completions` URL).

Uses the native `fireworks-ai` SDK (alpha) rather than the OpenAI SDK
pointed at Fireworks' OpenAI-compatible endpoint, so this test
exercises the path Fireworks documents as the primary one for Python
consumers.
"""

from collections.abc import Iterator

from fireworks import Fireworks

from _harness.interface import TestConfig

# deepseek-v4-pro is a hybrid reasoning model; with thinking enabled the
# reasoning tokens get counted in `output_tokens` and vary run-to-run
# even at temperature=0, breaking the otel exact-match assertion.
_FIREWORKS_THINKING_OFF = {"type": "disabled"}


class Client:
    DEFAULT_MODEL = "accounts/fireworks/models/deepseek-v4-pro"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = Fireworks(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=64,
            thinking=_FIREWORKS_THINKING_OFF,
        )
        if not response.choices:
            raise RuntimeError("no choices in response")
        return response.choices[0].message.content or ""

    def send_streaming(self, prompt: str) -> Iterator[str]:
        stream = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=64,
            thinking=_FIREWORKS_THINKING_OFF,
            stream=True,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            delta = chunk.choices[0].delta.content
            if delta:
                yield delta
