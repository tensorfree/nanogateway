"""OpenAI Responses API client for the AWS Bedrock *mantle* e2e harness.

Driven by `python -m _harness.runner bedrock_mantle_responses_simple` from
the otel-exact-match harness. The runner passes the gateway base URL via
`NANOGATEWAY_BASE_URL`; the OpenAI SDK appends `/responses` itself, so the
base URL should end at the provider's `/v1` root
(`<gateway>/v1/proxy/aws_bedrock/v1`).

Targets Amazon Bedrock's `bedrock-mantle` endpoint, which exposes the
OpenAI Responses API (`bedrock-mantle.<region>.api.aws/v1/responses`) for
`gpt-oss` models. The client-side `api_key` is a placeholder the gateway
ignores in builtin mode — the gateway re-authenticates upstream with its
own Bedrock mantle API key (the `bearer` credential resolved from
`AWS_MANTLE_API_KEY`), not SigV4.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "openai.gpt-oss-120b"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        # `store=False` keeps the call stateless (no 30-day retention,
        # no `previous_response_id` chaining) so reruns are independent;
        # `temperature=0` + the small `max_output_tokens` pin the output
        # for the exact-match assertion (alongside the CI MITM cache).
        response = self._client.responses.create(
            model=self._cfg.model,
            input=prompt,
            temperature=0.0,
            max_output_tokens=64,
            store=False,
        )
        return response.output_text

    def send_streaming(self, prompt: str) -> Iterator[str]:
        # The exact-match coverage only drives `send_request`; a streaming
        # variant would consume `response.output_text.delta` events.
        with self._client.responses.stream(
            model=self._cfg.model,
            input=prompt,
            temperature=0.0,
            max_output_tokens=64,
            store=False,
        ) as stream:
            for event in stream:
                if getattr(event, "type", None) == "response.output_text.delta":
                    yield event.delta
