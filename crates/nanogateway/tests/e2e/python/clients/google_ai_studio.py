"""Google AI Studio `generateContent` smoke-test client.

Driven by `python -m _harness.runner clients.google_ai_studio`. Asks
Gemini for the capital of Japan via the `google-genai` SDK in AI
Studio mode (no `vertexai=True`); the Rust harness asserts the
response contains "Tokyo".

The AI Studio path is materially simpler than Vertex: no ADC, no
project id discovery — the SDK authenticates with a flat
`GEMINI_API_KEY` that the gateway's builtin `google_ai_studio`
provider also reads (and forwards as `x-goog-api-key`). The Python
side picks the key up from the env directly via `api_key=...`; the
runner's `TestConfig.api_key` is the gateway-side bearer, which is
irrelevant for the builtin-credential cell.
"""

import os

from google import genai
from google.genai.types import HttpOptions

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "gemini-2.5-flash"
    DEFAULT_PROMPT = "What is the capital of Japan? Reply in one word."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        api_key = os.environ.get("GEMINI_API_KEY")
        if not api_key:
            raise RuntimeError(
                "GEMINI_API_KEY must be set to drive the AI Studio Python SDK "
                "smoke test (the SDK signs its own client-side request; the "
                "gateway re-signs from its own GEMINI_API_KEY on the upstream "
                "hop)"
            )
        self._client = genai.Client(
            api_key=api_key,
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
