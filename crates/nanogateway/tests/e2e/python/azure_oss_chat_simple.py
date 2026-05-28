"""Azure OSS / Foundry models inference client for the e2e harness.

Driven by `python -m _harness.runner azure_oss_chat_simple`. Foundry's
`/models/chat/completions` speaks OpenAI Chat Completions on the wire,
so the OpenAI SDK works unchanged against
`/v1/proxy/azure_oss/models` (the SDK appends `/chat/completions`).
`default_query` carries the required `api-version`. Auth is `api-key`
(the gateway rewrites the OpenAI SDK's outbound `Authorization: Bearer`
to `api-key` on the upstream hop).
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "Kimi-K2.5"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(
            base_url=f"{cfg.base_url}/models",
            api_key=cfg.api_key,
            default_query={"api-version": "2024-05-01-preview"},
        )

    def send_request(self, prompt: str) -> str:
        response = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=1024,
        )
        if not response.choices:
            raise RuntimeError("no choices in response")
        return response.choices[0].message.content or ""

    def send_streaming(self, prompt: str) -> Iterator[str]:
        stream = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=1024,
            stream=True,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            delta = chunk.choices[0].delta.content
            if delta:
                yield delta
