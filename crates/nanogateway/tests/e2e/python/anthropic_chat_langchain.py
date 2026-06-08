"""LangChain `ChatAnthropic` client for the e2e harness.

Drives the Anthropic provider's messages endpoint through LangChain's
`ChatAnthropic` wrapper, which in turn calls the Anthropic Python SDK.
The Anthropic SDK natively authenticates via `x-api-key`; the gateway
strips that header and re-signs upstream with its own
`ANTHROPIC_API_KEY`. The extra `Authorization: Bearer <api_key>`
default header is what the gateway uses for its client-side
workspace-bearer check (gateway-auth cell). In builtin mode the
gateway ignores it. For the dynamic cell the client additionally
sends `nanogateway-dynamic-anthropic_api_key`, which
`proxy-dynamic.toml` substitutes into the upstream `x-api-key` header,
and intentionally passes a fake `api_key` to the SDK so the outbound
`x-api-key` is a known-bad value — if the gateway's `x-api-key` strip
or its dynamic override regresses, the test fails loudly instead of
silently passing.
"""

from collections.abc import Iterator

from langchain_anthropic import ChatAnthropic

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "claude-haiku-4-5"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        headers: dict[str, str] = {"Authorization": f"Bearer {cfg.api_key}"}
        if cfg.auth_mode == "dynamic":
            headers["nanogateway-dynamic-anthropic_api_key"] = cfg.api_key
            sdk_api_key = "fake-not-a-real-anthropic-key"
        else:
            sdk_api_key = cfg.api_key
        self._chat = ChatAnthropic(
            model=cfg.model,
            api_key=sdk_api_key,
            base_url=cfg.base_url,
            default_headers=headers,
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
