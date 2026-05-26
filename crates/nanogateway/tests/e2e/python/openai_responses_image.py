"""OpenAI Responses API image-generation client for the e2e harness.

Driven by `python -m _harness.runner openai_responses_image` from the
otel-exact-match harness in `tests/e2e/otel_exact_match.rs`. The runner
passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the gateway's
builtin `openai` provider routes `/v1/proxy/openai/v1/responses` to
`api.openai.com/v1/responses` with the resolved bearer token.

Uses the Responses API's built-in `image_generation` tool, which delegates
to OpenAI's image model server-side. The tool call surfaces in the
captured span tree as an `image_generation_call` item under
`gen_ai.output.messages` (Responses parser maps hosted-tool-call items to
`GenAiPart::ServerToolCall`). The tool's `result` field carries a base64
PNG that varies per run and inflates the captured payload, so the Rust
harness redacts `gen_ai.output.messages` plus the usage token counters
via `extra_masked_attributes`.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "gpt-4.1-mini"
    DEFAULT_PROMPT = "Generate a small image of a red circle on a white background."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        # Tune for minimum payload: `1024x1024` is the smallest size the
        # image_generation tool accepts; `webp` is the most compact of
        # the supported output formats; `output_compression: 0` requests
        # maximum lossy compression (the field only applies to webp/jpeg
        # and is ignored for png); `quality: "low"` minimizes model
        # effort. The OTel attribute capture is unaffected — `extra` on
        # `GenAiToolDefinition::Generic` preserves every knob verbatim.
        response = self._client.responses.create(
            model=self._cfg.model,
            input=prompt,
            tools=[
                {
                    "type": "image_generation",
                    "quality": "low",
                    "size": "1024x1024",
                    "output_format": "webp",
                    "output_compression": 0,
                }
            ],
        )
        # Pull the `image_generation_call` output item out of the response
        # so we can confirm the hosted tool actually ran. Returning a
        # short marker (id + a slice of the base64 result) keeps the
        # runner's non-empty-response check happy without dumping the
        # whole base64 payload to stdout.
        for item in response.output:
            if getattr(item, "type", None) == "image_generation_call":
                result = getattr(item, "result", "") or ""
                return f"image_generation_call:{item.id}:{len(result)}"
        raise RuntimeError(
            f"no image_generation_call in response output: {response.output!r}"
        )

    def send_streaming(self, prompt: str) -> Iterator[str]:
        # Streaming exercise isn't part of the exact-match coverage for
        # the Responses image-generation case; the harness only drives
        # `send_request`. Implementing this would require handling
        # `response.image_generation_call.partial_image` events.
        raise NotImplementedError(
            "openai_responses_image does not implement send_streaming"
        )
