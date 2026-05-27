"""Anthropic Messages client for the e2e harness.

Driven by `python -m _harness.runner anthropic_messages_simple` from
the otel-exact-match harness. The runner passes the gateway base URL
via `NANOGATEWAY_BASE_URL`; the Anthropic SDK appends `/v1/messages`
itself, so the URL should include only the `/v1/proxy/<provider>`
prefix.
"""

from collections.abc import Iterator

from anthropic import Anthropic

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "claude-haiku-4-5"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        # The Anthropic SDK natively authenticates via `x-api-key`. The
        # gateway strips that header and re-signs upstream with its own
        # `ANTHROPIC_API_KEY`. The extra `Authorization: Bearer ...`
        # default header is what the gateway uses for its own
        # client-side workspace-bearer check (gateway-auth cell). In
        # builtin mode the gateway ignores it. For the dynamic cell the
        # client additionally sends `nanogateway-dynamic-anthropic_api_key`,
        # which `proxy-dynamic.toml` substitutes into the upstream
        # `x-api-key` header.
        headers: dict[str, str] = {"Authorization": f"Bearer {cfg.api_key}"}
        if cfg.auth_mode == "dynamic":
            headers["nanogateway-dynamic-anthropic_api_key"] = cfg.api_key
        self._client = Anthropic(
            base_url=cfg.base_url,
            api_key=cfg.api_key,
            default_headers=headers,
        )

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
        # `messages.stream` is the high-level helper that surfaces a
        # `text_stream` iterator — it parses the SSE event types
        # (`content_block_delta` etc.) for us and yields raw text
        # fragments in arrival order.
        with self._client.messages.stream(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            max_tokens=64,
        ) as stream:
            yield from stream.text_stream
