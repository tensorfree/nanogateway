#!/usr/bin/env python3
"""Drive a single AWS Bedrock Converse request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - BEDROCK_ENDPOINT_URL: the gateway base URL with the
    `/v1/proxy/aws_bedrock` suffix (boto3 appends
    `/model/<modelId>/converse` itself).

Uses **fake** static credentials on the client side. boto3 signs the
request to the gateway with SigV4 using those fake creds + the inline
`us-east-1` region; the gateway parses the region out of the
`Authorization` header and re-signs the upstream request with its real
env-var AWS credentials. So this script needs no real AWS creds; the
gateway subprocess does.

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

import boto3


def main() -> int:
    client = boto3.client(
        "bedrock-runtime",
        endpoint_url=os.environ["BEDROCK_ENDPOINT_URL"],
        aws_access_key_id="FakeKey",
        aws_secret_access_key="FakeSecret",
        region_name="us-east-1",
    )
    response = client.converse(
        modelId="global.anthropic.claude-haiku-4-5-20251001-v1:0",
        messages=[
            {
                "role": "user",
                "content": [{"text": "Please respond with only the word 'Hello'."}],
            }
        ],
        inferenceConfig={"maxTokens": 64, "temperature": 0.0},
    )
    output = response.get("output", {}).get("message", {})
    if not output.get("content"):
        print("no content in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
