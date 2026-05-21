"""OpenRouter Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner openrouter_chat_simple` from the
otel-exact-match harness. The runner passes the gateway base URL via
`NANOGATEWAY_BASE_URL`; the OpenAI SDK appends `/chat/completions`
itself, and OpenRouter's chat completions endpoint sits under
`/api/v1/` rather than `/v1/`.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig

# OpenRouter-specific routing extensions passed via the OpenAI SDK's
# `extra_body` to make the request deterministic:
#
# - `provider.order=["OpenAI"]` + `allow_fallbacks=false` pins the
#   underlying backend to OpenAI. Without this, OpenRouter may serve
#   the request from Azure (or another OpenAI-compatible host) whose
#   tokenizer / `usage` reporting differs by ±1 on `output_tokens`
#   for identical responses at T=0.
# - `usage.include=true` asks OpenRouter to forward the upstream
#   `usage` block unmodified.
_OPENROUTER_EXTRA = {
    "provider": {"order": ["OpenAI"], "allow_fallbacks": False},
    "usage": {"include": True},
}


class Client:
    DEFAULT_MODEL = "openai/gpt-4o-mini"
    DEFAULT_PROMPT = "Hello from the exact-match test."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=64,
            extra_body=_OPENROUTER_EXTRA,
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
            stream=True,
            extra_body=_OPENROUTER_EXTRA,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            delta = chunk.choices[0].delta.content
            if delta:
                yield delta
