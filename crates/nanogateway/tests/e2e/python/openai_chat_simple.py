"""OpenAI Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner openai_chat_simple` from both the
otel-exact-match harness in `tests/e2e/otel_exact_match.rs` and the SDK
matrix helper. The runner passes the gateway base URL via
`NANOGATEWAY_BASE_URL`; the gateway's `openai` provider routes
`/v1/proxy/openai/v1/chat/completions` to
`api.openai.com/v1/chat/completions` with the resolved bearer token.

The SDK natively sends `api_key` as `Authorization: Bearer`. Auth-mode
behavior:

- `builtin`: the gateway resolves the bearer from its own
  `OPENAI_API_KEY` env; the SDK's outbound key is a placeholder it
  ignores.
- `gateway-auth`: the gateway's auth middleware checks
  `Authorization: Bearer <workspace-key>`, which is exactly the bearer
  the SDK sends.
- `dynamic`: the gateway resolves the upstream bearer from the inbound
  `nanogateway-dynamic-openai_api_key` header. The client self-supplies
  the real OpenAI key via that header and intentionally passes a fake
  `api_key` to the SDK so the outbound `Authorization: Bearer` is a
  known-bad value — if the gateway's dynamic override regresses and the
  SDK's header reaches upstream, the upstream returns 401 and the test
  fails loudly rather than passing via a silent env-fallback.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "gpt-4o-mini"
    DEFAULT_PROMPT = "Hello from the exact-match test."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        if cfg.auth_mode == "dynamic":
            # Send the real key only via the dynamic header; pass a fake
            # `api_key` to the SDK so the outbound `Authorization: Bearer`
            # is a known-bad value the gateway's dynamic resolution must
            # replace. See the module docstring for why.
            default_headers = {"nanogateway-dynamic-openai_api_key": cfg.api_key}
            sdk_api_key = "fake-not-a-real-openai-key"
        else:
            default_headers = None
            sdk_api_key = cfg.api_key
        self._client = OpenAI(
            base_url=cfg.base_url,
            api_key=sdk_api_key,
            default_headers=default_headers,
        )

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
