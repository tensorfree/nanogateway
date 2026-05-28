"""Azure Anthropic (Microsoft Foundry) Messages client for the e2e harness.

Driven by `python -m _harness.runner azure_anthropic_messages_simple`.
Claude on Foundry speaks native Anthropic Messages, so the official
`anthropic` Python SDK works unchanged once we point its `base_url`
at the gateway's `/v1/proxy/azure_anthropic/anthropic` prefix (the
SDK appends `/v1/messages` itself). Auth is `x-api-key`.
"""

from collections.abc import Iterator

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

    def send_streaming(self, prompt: str) -> Iterator[str]:
        with self._client.messages.stream(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            max_tokens=64,
        ) as stream:
            yield from stream.text_stream
