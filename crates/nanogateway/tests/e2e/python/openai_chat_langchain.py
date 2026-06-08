"""LangChain `ChatOpenAI` client for the e2e harness.

Drives the OpenAI provider's chat completions endpoint through
LangChain's `ChatOpenAI` wrapper, which in turn calls the OpenAI Python
SDK. The underlying OpenAI SDK sends `Authorization: Bearer <api_key>`
natively, which is what the gateway's auth middleware checks in the
gateway-auth cell (and what `dynamic::openai_api_key` substitutes
upstream in the dynamic cell). For the dynamic cell the client
self-supplies the real OpenAI key via the
`nanogateway-dynamic-openai_api_key` header and intentionally passes a
fake `api_key` to the SDK so the outbound `Authorization: Bearer` is a
known-bad value — if the gateway's dynamic override regresses and the
gateway falls back to the SDK auth header, the test fails loudly
instead of silently passing.
"""

from collections.abc import Iterator

from langchain_openai import ChatOpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "gpt-4o-mini"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        default_headers: dict[str, str] = {}
        if cfg.auth_mode == "dynamic":
            default_headers["nanogateway-dynamic-openai_api_key"] = cfg.api_key
            sdk_api_key = "fake-not-a-real-openai-key"
        else:
            sdk_api_key = cfg.api_key
        self._chat = ChatOpenAI(
            model=cfg.model,
            api_key=sdk_api_key,
            base_url=cfg.base_url,
            default_headers=default_headers,
            temperature=0,
            max_tokens=64,
        )

    def send_request(self, prompt: str) -> str:
        response = self._chat.invoke([{"role": "user", "content": prompt}])
        if not isinstance(response.content, str):
            raise RuntimeError(
                f"expected string content from {self._cfg.model}, got {type(response.content).__name__}"
            )
        return response.content

    def send_streaming(self, prompt: str) -> Iterator[str]:
        for chunk in self._chat.stream([{"role": "user", "content": prompt}]):
            if isinstance(chunk.content, str) and chunk.content:
                yield chunk.content
