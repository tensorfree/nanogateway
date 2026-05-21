"""GCP Vertex `generateContent` smoke-test client.

Driven by `python -m _harness.runner clients.gcp_vertex`. Asks Gemini
for the capital of Japan via the `google-genai` SDK in Vertex mode; the
Rust harness asserts the response contains "Tokyo".

Unlike the otel-exact-match client (`gcp_vertex_generate_simple` at the
top of `tests/e2e/python/`), this one is built for substring-match
smoke testing: no `temperature=0.0` / `max_output_tokens` / `thinking_budget=0`
pins. It hardcodes `locations/global` so callers don't need to thread a
region — the smoke matrix is about auth modes and streaming, not region
handling (the Rust e2e in `providers/gcp_vertex.rs` covers regional
routing separately).

Project id is discovered via `google.auth.default()` rather than read
from env. Passing `HttpOptions(base_url=...)` to `genai.Client` short-
circuits the SDK's own project/location auto-discovery (it assumes a
caller pointing at a custom URL knows what they want), so the client
has to walk the same ADC chain itself.
"""

import google.auth
from google import genai
from google.genai.types import HttpOptions

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "gemini-3-flash-preview"
    DEFAULT_PROMPT = "What is the capital of Japan? Reply in one word."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        _, project = google.auth.default()
        if project is None:
            raise RuntimeError(
                "ADC did not surface a project id — run "
                "`gcloud auth application-default login` or set "
                "`GOOGLE_CLOUD_PROJECT`/`GOOGLE_CLOUD_QUOTA_PROJECT`"
            )
        self._client = genai.Client(
            vertexai=True,
            project=project,
            location="global",
            http_options=HttpOptions(base_url=cfg.base_url),
        )

    def send_request(self, prompt: str) -> str:
        response = self._client.models.generate_content(
            model=self._cfg.model,
            contents=prompt,
        )
        if not response.candidates:
            raise RuntimeError(f"no candidates in response: {response}")
        candidate = response.candidates[0]
        if not candidate.content or not candidate.content.parts:
            return ""
        parts = [part.text for part in candidate.content.parts if part.text]
        return "".join(parts)
