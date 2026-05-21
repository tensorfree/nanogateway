"""AWS Bedrock Converse client for the e2e harness.

Driven by `python -m _harness.runner aws_bedrock_converse_simple` from
the otel-exact-match harness. The runner passes the gateway base URL
via `NANOGATEWAY_BASE_URL`; boto3 appends `/model/<modelId>/converse`
itself.

Uses fake static credentials on the client side. boto3 signs the
request to the gateway with SigV4 using those fake creds + the inline
`us-east-1` region; the gateway parses the region out of the
`Authorization` header and re-signs the upstream request with its real
env-var AWS credentials. So this client needs no real AWS creds; the
gateway subprocess does.
"""

import boto3

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "global.anthropic.claude-haiku-4-5-20251001-v1:0"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = boto3.client(
            "bedrock-runtime",
            endpoint_url=cfg.base_url,
            aws_access_key_id="FakeKey",
            aws_secret_access_key="FakeSecret",
            region_name="us-east-1",
        )

    def send_request(self, prompt: str) -> str:
        response = self._client.converse(
            modelId=self._cfg.model,
            messages=[
                {
                    "role": "user",
                    "content": [{"text": prompt}],
                }
            ],
            inferenceConfig={"maxTokens": 64, "temperature": 0.0},
        )
        output = response.get("output", {}).get("message", {})
        content = output.get("content")
        if not content:
            raise RuntimeError("no content in response")
        parts = [block.get("text", "") for block in content if "text" in block]
        return "".join(parts)
