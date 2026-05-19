#!/usr/bin/env python3
"""Drive a single Anthropic Messages request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - ANTHROPIC_BASE_URL: the gateway base URL with the
    `/v1/proxy/<provider>` suffix (the Anthropic SDK appends `/v1/messages`
    itself).

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

from anthropic import Anthropic


def main() -> int:
    client = Anthropic(
        base_url=os.environ["ANTHROPIC_BASE_URL"],
        api_key="fake-nanogateway-key",  # The real key is applied by nanogateway
    )
    response = client.messages.create(
        model="claude-haiku-4-5",
        messages=[
            {"role": "user", "content": "Please respond with only the word 'Hello'."}
        ],
        max_tokens=64,
    )
    if not response.content:
        print("no content in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
