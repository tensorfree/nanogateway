"""Anthropic Messages client for the e2e harness.

Driven by `python -m _harness.runner anthropic_messages_simple` from
the otel-exact-match harness. The runner passes the gateway base URL
via `NANOGATEWAY_BASE_URL`; the Anthropic SDK appends `/v1/messages`
itself, so the URL should include only the `/v1/proxy/<provider>`
prefix.
"""

from anthropic import Anthropic

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "claude-haiku-4-5"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = Anthropic(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.messages.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            max_tokens=64,
        )
        if not response.content:
            raise RuntimeError("no content in response")
        parts = [block.text for block in response.content if getattr(block, "type", None) == "text"]
        return "".join(parts)
