"""Google AI Studio `generateContent` client for the e2e harness.

Driven by `python -m _harness.runner google_ai_studio_generate_simple`.
The runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`, the
model id via `NANOGATEWAY_MODEL`, and the api key (a placeholder in
builtin / the gateway-issued workspace bearer in gateway-auth) via
`NANOGATEWAY_API_KEY`.

Uses the `google-genai` SDK in AI Studio mode (no `vertexai=True`).
The SDK natively sends the api key as `x-goog-api-key` — the gateway
strips that and re-signs with its own `GEMINI_API_KEY` env on the
upstream hop. The `gateway-auth` cell additionally needs an
`Authorization: Bearer <workspace-key>` header so the gateway's auth
middleware accepts the request; we inject that via
`HttpOptions(headers=...)`. Builtin mode also injects the bearer for
symmetry — the gateway ignores it when `auth.required = false`.
"""

from collections.abc import Iterator

from google import genai
from google.genai.types import GenerateContentConfig, HttpOptions, ThinkingConfig

from _harness.interface import TestConfig

# `thinking_budget=0` disables reasoning on the Gemini 2.5 / 3 families
# that support it. Without this, the model spends its output budget on
# hidden reasoning tokens before emitting any user-visible text (so a
# tight `max_output_tokens=64` returns zero text parts under
# `finish_reason=length`).
_GENERATE_CONFIG = GenerateContentConfig(
    temperature=0.0,
    max_output_tokens=64,
    thinking_config=ThinkingConfig(thinking_budget=0),
)


class Client:
    DEFAULT_MODEL = "gemini-2.5-flash"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        # The `Authorization: Bearer ...` header is what the gateway's
        # auth middleware checks in the gateway-auth cell; in builtin
        # mode the gateway ignores it. The dynamic cell additionally
        # sends `nanogateway-dynamic-api_key: <api_key>` so the gateway
        # substitutes that value into the upstream `x-goog-api-key`
        # header per `proxy-dynamic.toml`.
        headers: dict[str, str] = {"Authorization": f"Bearer {cfg.api_key}"}
        if cfg.auth_mode == "dynamic":
            headers["nanogateway-dynamic-api_key"] = cfg.api_key
        self._client = genai.Client(
            api_key=cfg.api_key,
            http_options=HttpOptions(
                base_url=cfg.base_url,
                headers=headers,
            ),
        )

    def send_request(self, prompt: str) -> str:
        response = self._client.models.generate_content(
            model=self._cfg.model,
            contents=prompt,
            config=_GENERATE_CONFIG,
        )
        if not response.candidates:
            raise RuntimeError(f"no candidates in response: {response}")
        candidate = response.candidates[0]
        if not candidate.content or not candidate.content.parts:
            return ""
        parts = [part.text for part in candidate.content.parts if part.text]
        return "".join(parts)

    def send_streaming(self, prompt: str) -> Iterator[str]:
        # Parse `candidates[0].content.parts` directly rather than using
        # the `.text` convenience accessor: `.text` raises `ValueError`
        # when a chunk contains a non-text part (e.g. a usage-only final
        # chunk), which would surface as a client exception even though
        # the stream itself is fine. Mirrors the defensive shape of
        # `send_request` above and `gcp_vertex_generate_simple.py`.
        stream = self._client.models.generate_content_stream(
            model=self._cfg.model,
            contents=prompt,
            config=_GENERATE_CONFIG,
        )
        for chunk in stream:
            if not chunk.candidates:
                continue
            candidate = chunk.candidates[0]
            if not candidate.content or not candidate.content.parts:
                continue
            for part in candidate.content.parts:
                text = getattr(part, "text", None)
                if text:
                    yield text
