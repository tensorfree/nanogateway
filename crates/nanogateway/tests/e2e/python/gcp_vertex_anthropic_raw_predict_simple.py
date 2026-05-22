"""Vertex Anthropic `:rawPredict` client for the e2e harness.

Driven by `python -m _harness.runner gcp_vertex_anthropic_raw_predict_simple`
from the otel-exact-match harness. The runner passes the gateway base
URL via `NANOGATEWAY_BASE_URL`; `AnthropicVertex` appends
`/v1/projects/<proj>/locations/<region>/publishers/anthropic/models/<model>:rawPredict`
to the base URL, so the URL should include only the
`/v1/proxy/<provider>` prefix. Auth is via Google ADC; the gateway
strips the inbound Authorization and re-signs upstream with its own
`gcp` credential.
"""

import os
from collections.abc import Iterator

from anthropic import AnthropicVertex

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "claude-haiku-4-5@20251001"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        project = os.environ["GOOGLE_CLOUD_PROJECT"]
        region = os.environ.get("VERTEX_ANTHROPIC_REGION", "us-east5")
        # AnthropicVertex appends `/projects/.../publishers/anthropic/
        # models/<model>:rawPredict` to `base_url` and expects the base
        # to end in `/v1` (matching its default
        # `https://<region>-aiplatform.googleapis.com/v1`). Mirror that
        # so the gateway's `/locations/.../publishers/anthropic/models/
        # <model>:rawPredict` regex SpecialRoute matches.
        self._client = AnthropicVertex(
            base_url=f"{cfg.base_url}/v1",
            project_id=project,
            region=region,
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
        with self._client.messages.stream(
            model=self._cfg.model,
            messages=[{"role": "user", "content": prompt}],
            max_tokens=64,
        ) as stream:
            yield from stream.text_stream
