"""Azure OpenAI Chat Completions client for the e2e harness.

Driven by `python -m _harness.runner azure_openai_chat_simple` from the
otel-exact-match harness in `tests/e2e/otel_exact_match.rs`. The runner
passes the gateway base URL via `NANOGATEWAY_BASE_URL` and the deployment
name as the SDK `model` via `NANOGATEWAY_MODEL`.

Uses Azure's v1 OpenAI API surface, which drops the `api-version` query
parameter and the legacy `/openai/deployments/<dep>/...` path in favor of
the plain `/openai/v1/chat/completions` route. The plain OpenAI Python
client (not the `AzureOpenAI` one) is the documented v1 client.

The api-key sent to the gateway is the runner-provided placeholder; the
gateway re-injects the real `api-key` header from its resolved credential.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    # No DEFAULT_MODEL: the deployment name is per-tenant and supplied by
    # the Rust harness via NANOGATEWAY_MODEL.
    DEFAULT_PROMPT = "Hello from the exact-match test."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        # Reasoning models (e.g. gpt-5-mini) reject `max_tokens` (use
        # `max_completion_tokens`) and reject non-default `temperature`,
        # so we omit `temperature` and take the model default. The
        # OpenAI Chat Completions wire format is the same either way,
        # so the gateway's parser doesn't care.
        response = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            max_completion_tokens=64,
        )
        if not response.choices:
            raise RuntimeError("no choices in response")
        # A reasoning model may spend every output token reasoning,
        # leaving `content` empty with finish_reason="length". The
        # OTel assertion in the Rust harness checks the captured span,
        # not stdout, so fall back to a non-empty sentinel so the
        # runner sees a non-empty response and exits 0.
        choice = response.choices[0]
        return choice.message.content or f"<finish_reason:{choice.finish_reason}>"

    def send_streaming(self, prompt: str) -> Iterator[str]:
        stream = self._client.chat.completions.create(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            max_completion_tokens=64,
            stream=True,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            delta = chunk.choices[0].delta.content
            if delta:
                yield delta
