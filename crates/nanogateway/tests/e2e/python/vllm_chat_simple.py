"""vLLM Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner vllm_chat_simple`. vLLM speaks
OpenAI Chat Completions on the wire, so the OpenAI SDK works unchanged
against the gateway's `/v1/proxy/vllm` prefix — the SDK appends
`/chat/completions` itself.

Qwen3 ships a hybrid reasoning mode; `enable_thinking=false` (passed
via `chat_template_kwargs` in `extra_body`) is necessary so the model
emits a visible answer instead of spending the budget on hidden
reasoning. Mirrors the Rust e2e in `providers/vllm.rs`.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig

_VLLM_EXTRA = {"chat_template_kwargs": {"enable_thinking": False}}


class Client:
    DEFAULT_MODEL = "Qwen/Qwen3-1.7B"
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
            extra_body=_VLLM_EXTRA,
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
            extra_body=_VLLM_EXTRA,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            delta = chunk.choices[0].delta.content
            if delta:
                yield delta
