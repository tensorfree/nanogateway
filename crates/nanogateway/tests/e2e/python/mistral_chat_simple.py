"""Mistral Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner mistral_chat_simple` from the
otel-exact-match harness in `tests/e2e/otel_exact_match.rs`. The runner
passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the gateway's
builtin `mistral` provider routes `/v1/proxy/mistral/v1/chat/completions`
to `api.mistral.ai/v1/chat/completions` with the resolved bearer token.
"""

from mistralai import Mistral

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "mistral-small-latest"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = Mistral(server_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.chat.complete(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            max_tokens=64,
        )
        if not response.choices:
            raise RuntimeError("no choices in response")
        return response.choices[0].message.content or ""
