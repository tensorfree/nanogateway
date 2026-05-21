"""Together Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner together_chat_simple` from the
otel-exact-match harness. The runner passes the gateway base URL via
`NANOGATEWAY_BASE_URL`; the Together SDK appends `/chat/completions`
itself.

Uses the native `together` SDK rather than the OpenAI SDK pointed at
Together's OpenAI-compatible endpoint, so this test exercises the path
Together documents as the primary one for Python consumers.
"""

from collections.abc import Iterator

from together import Together

from _harness.interface import TestConfig


class Client:
    # Qwen3 Instruct variant — the non-reasoning sibling of
    # `Qwen3-235B-A22B-Thinking-2507-tput`. Tried gpt-oss-120b first,
    # but Together's gpt-oss endpoint requires `reasoning_effort` to be
    # one of low/medium/high (no "off"), and even at `"low"` the output
    # token count drifts between live calls — fatal for an exact-match
    # assertion.
    DEFAULT_MODEL = "Qwen/Qwen3-235B-A22B-Instruct-2507-tput"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = Together(base_url=cfg.base_url, api_key=cfg.api_key)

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

    def send_streaming(self, prompt: str) -> Iterator[str]:
        stream = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=64,
            stream=True,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            delta = chunk.choices[0].delta.content
            if delta:
                yield delta
