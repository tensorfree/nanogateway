#!/usr/bin/env python3
"""Drive a single Together Chat Completions request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - TOGETHER_BASE_URL: the gateway base URL with the
    `/v1/proxy/together/v1` suffix (the Together SDK appends
    `/chat/completions` itself).

Uses the native `together` SDK (`from together import Together`) rather
than the OpenAI SDK pointed at Together's OpenAI-compatible endpoint, so
this test exercises the path Together documents as the primary one for
Python consumers (https://docs.together.ai/docs/quickstart).

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

from together import Together


def main() -> int:
    client = Together(
        base_url=os.environ["TOGETHER_BASE_URL"],
        api_key="fake-nanogateway-key",  # The real key is applied by nanogateway
    )
    response = client.chat.completions.create(
        # Qwen3 Instruct variant — the non-reasoning sibling of
        # `Qwen3-235B-A22B-Thinking-2507-tput`. Tried gpt-oss-120b first,
        # but Together's gpt-oss endpoint requires `reasoning_effort` to
        # be one of low/medium/high (no "off"), and even at `"low"` the
        # output token count drifts between live calls — fatal for an
        # exact-match assertion.
        model="Qwen/Qwen3-235B-A22B-Instruct-2507-tput",
        messages=[
            {"role": "user", "content": "Please respond with only the word 'Hello'."}
        ],
        temperature=0.0,
        max_tokens=64,
    )
    if not response.choices:
        print("no choices in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
